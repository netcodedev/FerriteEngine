//! The MCP tool `editor_viewer`: drive the viewer workspace and read what
//! it shows (`BridgeRequest::Viewer`).
//!
//! It works on the viewer's state alone, so its tests need a
//! `ViewerState` over a test `Source` and no `EditorState`. What needs the
//! whole editor (switching the workspace, play mode) is done by the
//! handler's arm with the `Reply`.

use ferrite::core::{
    entity::component::{Property, PropertyValue},
    mcp_bridge::protocol::{ViewerCheckRequest, ViewerRequest},
    viewer::ProblemLevel,
};
use serde_json::{json, Map, Value};

use super::{ProblemMarks, SeedStep, Tab, ViewerState, TAB_3D};

/// The most seeds one check may run.
pub const MAX_CHECK: u32 = 100_000;
/// Seeds given as JSON numbers must be at most this (larger ones lose
/// digits in a double; give them as text).
const MAX_NUMBER_SEED: u64 = 1 << 53;

pub struct Reply {
    pub answer: Value,
    /// Switch to the viewer workspace (the handler's arm does it).
    pub show: bool,
}

/// Do what `request` asks, in this order: open, set, seed, step, build,
/// layers and problem marks, view, fit, camera, check; then answer. An error in any step
/// leaves the changes of the steps before it in place and says so.
pub fn request(viewer: &mut ViewerState, request: ViewerRequest) -> Result<Reply, String> {
    // A reload installed this frame, before the viewer's tick saw it: build
    // from the new code, not answer with the old.
    viewer.follow_reload();
    // And an asset changed this frame: answer with the materials as they
    // are now.
    viewer.follow_assets();
    let show = request.show.unwrap_or(
        request.viewer.is_some()
            || request.set.is_some()
            || request.seed.is_some()
            || request.step.is_some()
            || request.layers.is_some()
            || request.problem_marks.is_some()
            || request.view.is_some()
            || request.fit.is_some()
            || request.camera.is_some(),
    );
    // Problem marks need no output: a wrong name is refused before anything
    // is changed.
    let marks = match &request.problem_marks {
        Some(name) => Some(ProblemMarks::from_name(name).ok_or_else(|| {
            format!("unknown problem_marks '{name}' (all, warnings or off)")
        })?),
        None => None,
    };
    let mut changed = false;
    // An error after a change says that the change stays.
    let fail = |changed: bool, message: String| {
        if changed {
            format!("{message} (what came before it in this request was done)")
        } else {
            message
        }
    };

    // 1. The viewer.
    let names = viewer.names();
    match &request.viewer {
        Some(name) => {
            if !names.contains(name) {
                return Err(format!("no viewer '{name}'; the scripts offer: {}", list(&names)));
            }
            viewer.open(name);
            changed = true;
        }
        None if viewer.name.is_empty() => match names.as_slice() {
            [only] => {
                viewer.open(only);
                changed = true;
            }
            [] => return Err("no viewer is open and the scripts offer none".into()),
            _ => return Err(format!("no viewer is open; name one of: {}", list(&names))),
        },
        None => {}
    }

    // 2. Settings, seed, step.
    if let Some(set) = &request.set {
        set_properties(viewer, set, &mut changed).map_err(|e| fail(changed, e))?;
    }
    if let Some(seed) = &request.seed {
        let seed = parse_seed(seed).map_err(|e| fail(changed, e))?;
        viewer.step_seed(SeedStep::To(seed));
        changed = true;
    }
    if let Some(step) = &request.step {
        let step = match step.to_ascii_lowercase().as_str() {
            "next" => SeedStep::Next,
            "previous" => SeedStep::Previous,
            "random" => SeedStep::Random,
            other => return Err(fail(changed, format!("unknown step '{other}' (next, previous or random)"))),
        };
        viewer.step_seed(step);
        changed = true;
    }

    // 3. Build: layer and page names exist only in the output.
    if viewer.dirty || viewer.output.is_none() {
        viewer.build_now();
    }
    if viewer.output.is_none() {
        let why = viewer.message.map_or_else(|| "nothing was built".into(), |m| m.english(&viewer.name));
        return Err(fail(changed, why));
    }

    // 4. Layers and the tab, checked against the new output.
    if let Some(layers) = &request.layers {
        let valid = viewer.layer_names();
        let mut switches = Vec::new();
        for (name, shown) in layers {
            if !valid.contains(name) {
                return Err(fail(changed, format!("no layer '{name}'; the layers are: {}", list(&valid))));
            }
            let Some(shown) = shown.as_bool() else {
                return Err(fail(changed, format!("layer '{name}' takes true or false")));
            };
            switches.push((name, shown));
        }
        for (name, shown) in switches {
            viewer.set_layer(name, shown);
        }
        changed = true;
    }
    if let Some(marks) = marks {
        viewer.problem_marks = marks;
        changed = true;
    }
    if let Some(view) = &request.view {
        let pages = viewer.page_names();
        viewer.tab = if view.eq_ignore_ascii_case(TAB_3D) {
            Tab::View3d
        } else if pages.contains(view) {
            Tab::Page(view.clone())
        } else {
            let mut valid = vec![TAB_3D.to_string()];
            valid.extend(pages);
            return Err(fail(changed, format!("no page '{view}'; the views are: {}", list(&valid))));
        };
        changed = true;
    }

    // 5. Fit, then the camera: a camera given wins.
    if request.fit == Some(true) {
        viewer.fit();
    }
    if let Some(camera) = &request.camera {
        let o = &mut viewer.orbit;
        o.yaw_deg = camera.yaw_deg.unwrap_or(o.yaw_deg);
        o.pitch_deg = camera.pitch_deg.unwrap_or(o.pitch_deg);
        o.distance = camera.distance.unwrap_or(o.distance);
        o.target = camera.target.unwrap_or(o.target);
        *o = o.sanitized();
        changed = true;
    }

    // 6. The check: started or stopped, never waited for.
    if let Some(check) = &request.check {
        start_or_stop(viewer, check).map_err(|e| fail(changed, e))?;
    }

    Ok(Reply { answer: answer(viewer, request.texts == Some(true)), show })
}

/// Set the rows `set` names in the order the viewer lists them (a JSON
/// object has no order of its own): a preset before its archetype, "size
/// by seed" before a width. The rows are read again after each set, as
/// setting one may change the others' values, options and read-only state,
/// or bring rows in.
fn set_properties(viewer: &mut ViewerState, set: &Map<String, Value>, changed: &mut bool) -> Result<(), String> {
    let mut left: Vec<&String> = set.keys().collect();
    while !left.is_empty() {
        let properties = viewer.properties();
        let next = properties.iter().find_map(|p| left.iter().position(|name| **name == p.name).map(|at| (p, at)));
        let Some((property, at)) = next else {
            let valid: Vec<String> = properties.iter().map(|p| p.name.to_string()).collect();
            return Err(format!("no property '{}'; the viewer has: {}", left[0], list(&valid)));
        };
        let name = left.remove(at);
        let value = property_value(property, &set[name])?;
        if !viewer.set_property(name, value) {
            return Err(format!("the viewer refused {name} = {}", set[name]));
        }
        *changed = true;
    }
    Ok(())
}

fn start_or_stop(viewer: &mut ViewerState, check: &ViewerCheckRequest) -> Result<(), String> {
    if check.stop {
        viewer.stop_check();
    }
    if check.count == 0 {
        return if check.stop { Ok(()) } else { Err("check.count must be 1 or more (or stop: true)".into()) };
    }
    if check.count > MAX_CHECK {
        return Err(format!("check.count is at most {MAX_CHECK}"));
    }
    let from = match &check.from {
        Some(from) => parse_seed(from)?,
        None => viewer.seed,
    };
    viewer.start_check(from, check.count);
    Ok(())
}

fn list(names: &[String]) -> String {
    if names.is_empty() {
        "(none)".into()
    } else {
        names.join(", ")
    }
}

/// A seed from JSON: decimal or `0x` text, or a whole number up to 2^53.
pub fn parse_seed(value: &Value) -> Result<u64, String> {
    match value {
        Value::String(text) => parse_seed_text(text).ok_or_else(|| format!("'{text}' is not a seed (a decimal or 0x number)")),
        Value::Number(n) => match n.as_u64() {
            Some(seed) if seed <= MAX_NUMBER_SEED => Ok(seed),
            Some(_) => Err(format!("seed {n} is above 2^53: give it as text")),
            None => Err(format!("seed {n} is not a whole number of 0 or more")),
        },
        other => Err(format!("{other} is not a seed")),
    }
}

/// A seed as typed: decimal, or hexadecimal after `0x`.
pub fn parse_seed_text(text: &str) -> Option<u64> {
    let text = text.trim();
    match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// `value` as the kind of `property`.
fn property_value(property: &Property, value: &Value) -> Result<PropertyValue, String> {
    let name = &property.name;
    if property.read_only {
        return Err(format!("property '{name}' is read only"));
    }
    match &property.value {
        PropertyValue::Float(_) => value
            .as_f64()
            .map(|v| PropertyValue::Float(v as f32))
            .ok_or_else(|| format!("property '{name}' takes a number")),
        PropertyValue::Int(_) => value
            .as_i64()
            .or_else(|| value.as_f64().filter(|v| v.fract() == 0.0 && v.abs() < 9.0e15).map(|v| v as i64))
            .map(PropertyValue::Int)
            .ok_or_else(|| format!("property '{name}' takes a whole number")),
        PropertyValue::Bool(_) => value
            .as_bool()
            .map(PropertyValue::Bool)
            .ok_or_else(|| format!("property '{name}' takes true or false")),
        PropertyValue::Text(_) => {
            let Some(text) = value.as_str() else {
                return Err(format!("property '{name}' takes text"));
            };
            if let Some(options) = &property.options {
                if !options.iter().any(|o| o == text) {
                    return Err(format!("property '{name}' is one of: {}", list(options)));
                }
            }
            Ok(PropertyValue::Text(text.to_string()))
        }
    }
}

fn value_json(value: &PropertyValue) -> Value {
    match value {
        PropertyValue::Float(v) => json!(v),
        PropertyValue::Int(v) => json!(v),
        PropertyValue::Bool(v) => json!(v),
        PropertyValue::Text(v) => json!(v),
    }
}

pub fn level_name(level: ProblemLevel) -> &'static str {
    match level {
        ProblemLevel::Error => "error",
        ProblemLevel::Warning => "warning",
        ProblemLevel::Note => "note",
    }
}

/// The distinct material paths the output's parts name, in path order:
/// how many parts name each, and `error` (why its parts are drawn in their
/// colour) for one that is not used.
fn materials_json(viewer: &ViewerState) -> Vec<Value> {
    let Some(output) = viewer.output.as_deref() else {
        return Vec::new();
    };
    super::materials::counts(output)
        .into_iter()
        .map(|(path, parts)| match viewer.materials.get(path) {
            Some(Err(why)) => json!({ "path": path, "parts": parts, "error": why }),
            Some(Ok(_)) => json!({ "path": path, "parts": parts }),
            None => json!({ "path": path, "parts": parts, "error": "not resolved yet" }),
        })
        .collect()
}

/// What the viewer shows now.
pub fn answer(viewer: &ViewerState, texts: bool) -> Value {
    let properties: Vec<Value> = viewer
        .properties()
        .iter()
        .map(|p| {
            let mut row = Map::new();
            row.insert("name".into(), json!(p.name));
            row.insert("value".into(), value_json(&p.value));
            if let Some(options) = &p.options {
                row.insert("options".into(), json!(options));
            }
            if let Some((min, max)) = p.range {
                row.insert("range".into(), json!([min, max]));
            }
            if p.read_only {
                row.insert("read_only".into(), json!(true));
            }
            if p.action {
                row.insert("action".into(), json!(true));
            }
            Value::Object(row)
        })
        .collect();
    let output = viewer.output.as_deref();
    let layers: Vec<Value> = viewer
        .layer_names()
        .iter()
        .map(|name| json!({ "name": name, "shown": viewer.layer_shown(name) }))
        .collect();
    let stats: Vec<Value> = output.map_or(Vec::new(), |o| {
        o.stats
            .iter()
            .map(|s| match s.number {
                Some(n) => json!({ "name": s.name, "text": s.text, "number": n }),
                None => json!({ "name": s.name, "text": s.text }),
            })
            .collect()
    });
    let problems: Vec<Value> = output.map_or(Vec::new(), |o| {
        o.problems
            .iter()
            .map(|p| {
                let mut row = Map::new();
                row.insert("level".into(), json!(level_name(p.level)));
                row.insert("code".into(), json!(p.code));
                row.insert("text".into(), json!(p.text));
                if let Some((page, at)) = p.page {
                    row.insert("page".into(), json!(page));
                    row.insert("at".into(), json!(at));
                }
                if let Some(point) = p.point {
                    row.insert("point".into(), json!(point));
                }
                Value::Object(row)
            })
            .collect()
    });
    let o = viewer.orbit;
    let materials = materials_json(viewer);
    let mut answer = json!({
        "viewer": viewer.name,
        "viewers": viewer.names(),
        "seed": viewer.seed.to_string(),
        "properties": properties,
        "view": viewer.shown_tab().name(),
        "pages": viewer.page_names(),
        "layers": layers,
        "problem_marks": viewer.problem_marks.name(),
        "camera": { "yaw_deg": o.yaw_deg, "pitch_deg": o.pitch_deg, "distance": o.distance, "target": o.target },
        "bounds": viewer.bounds(),
        "stats": stats,
        "problems": problems,
        "materials": materials,
        "build_ms": viewer.build_ms,
        "triangles": viewer.triangles,
        "model_ms": viewer.model_ms,
        "message": viewer.message.map(|m| m.english(&viewer.name)),
        "note": Value::Null,
    });
    if let Some(check) = &viewer.check {
        let codes: Map<String, Value> = check
            .codes
            .iter()
            .map(|(code, (level, count, seeds))| {
                let seeds: Vec<String> = seeds.iter().map(u64::to_string).collect();
                (code.clone(), json!({ "level": level_name(*level), "count": count, "seeds": seeds }))
            })
            .collect();
        let numbers: Map<String, Value> = check
            .numbers
            .iter()
            .map(|(name, n)| (name.clone(), json!({ "min": n.min, "mean": n.mean(), "max": n.max })))
            .collect();
        let failed: Vec<Value> =
            check.failed.iter().map(|(seed, error)| json!({ "seed": seed.to_string(), "error": error })).collect();
        answer["check"] = json!({
            "running": check.running,
            "stopped": check.stopped(),
            "from": check.from.to_string(),
            "count": check.count,
            "done": check.done,
            "ms": check.ms,
            "failed_total": check.failed_total,
            "failed": failed,
            "codes": codes,
            "tags": check.tags,
            "numbers": numbers,
        });
    }
    if texts {
        answer["texts"] = json!(output.map_or(Vec::new(), |o| o
            .texts
            .iter()
            .map(|t| json!({ "name": t.name, "text": t.text }))
            .collect::<Vec<_>>()));
    }
    answer
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ferrite::core::mcp_bridge::protocol::ViewerCamera;

    use super::super::tests::{one_source, source};
    use super::*;

    fn parse(text: &str) -> ViewerRequest {
        serde_json::from_str(text).unwrap()
    }

    fn opened() -> ViewerState {
        let mut v = ViewerState::new(source());
        request(&mut v, parse(r#"{"viewer":"Boxes"}"#)).unwrap();
        v
    }

    #[test]
    fn set_converts_json_by_the_property_kind() {
        let mut v = opened();
        let reply = request(&mut v, parse(r#"{"set":{"size":2,"pages":true,"shape":"flat"}}"#)).unwrap();
        let properties = &reply.answer["properties"];
        assert_eq!(properties[0]["value"], json!(2.0));
        assert_eq!(properties[0]["range"], json!([0.0, 10.0]));
        assert_eq!(properties[1]["value"], json!(true));
        assert_eq!(properties[2]["value"], json!("flat"));
        assert_eq!(properties[2]["options"], json!(["cube", "flat"]));
        assert_eq!(properties[3]["action"], json!(true));
        assert_eq!(properties[4]["read_only"], json!(true));
        // An action is pressed with true.
        request(&mut v, parse(r#"{"set":{"reset":true}}"#)).unwrap();
        assert_eq!(v.properties()[0].value, PropertyValue::Float(0.0));
        for wrong in [r#"{"set":{"size":"big"}}"#, r#"{"set":{"pages":1}}"#, r#"{"set":{"shape":"round"}}"#, r#"{"set":{"count":3}}"#] {
            assert!(request(&mut v, parse(wrong)).is_err(), "{wrong}");
        }
        let error = request(&mut v, parse(r#"{"set":{"colour":1}}"#)).err().unwrap();
        assert!(error.contains("size, pages, shape, reset, count"), "{error}");
        // A refused value is an error too.
        assert!(request(&mut v, parse(r#"{"set":{"size":-1}}"#)).is_err());
    }

    #[test]
    fn seeds_read_decimal_hex_and_small_numbers() {
        assert_eq!(parse_seed(&json!("17")), Ok(17));
        assert_eq!(parse_seed(&json!("0x11")), Ok(17));
        assert_eq!(parse_seed(&json!("18446744073709551615")), Ok(u64::MAX));
        assert_eq!(parse_seed(&json!(17)), Ok(17));
        assert_eq!(parse_seed(&json!(1u64 << 53)), Ok(1 << 53));
        assert!(parse_seed(&json!((1u64 << 53) + 1)).is_err());
        assert!(parse_seed(&json!(-1)).is_err());
        assert!(parse_seed(&json!(1.5)).is_err());
        assert!(parse_seed(&json!("seventeen")).is_err());
        let mut v = opened();
        let reply = request(&mut v, parse(r#"{"seed":"0xff","step":"next"}"#)).unwrap();
        assert_eq!(reply.answer["seed"], json!("256"));
    }

    #[test]
    fn the_build_comes_before_view_and_layers() {
        let mut v = opened();
        let reply = request(&mut v, parse(r#"{"set":{"pages":true},"view":"Plan"}"#)).unwrap();
        assert_eq!(reply.answer["view"], json!("Plan"));
        assert_eq!(reply.answer["pages"], json!(["Plan"]));
        let reply = request(&mut v, parse(r#"{"view":"3D"}"#)).unwrap();
        assert_eq!(reply.answer["view"], json!("3d"));
    }

    #[test]
    fn unknown_layers_and_pages_are_errors_that_store_nothing() {
        let mut v = opened();
        let error = request(&mut v, parse(r#"{"layers":{"Glass":false,"Roof":false}}"#)).err().unwrap();
        assert!(error.contains("Glass, Body, Hidden"), "{error}");
        assert!(v.layer_shown("Glass"));
        assert!(v.layers.get("Boxes").is_none_or(|l| l.is_empty()));
        let error = request(&mut v, parse(r#"{"view":"Storey 2"}"#)).err().unwrap();
        assert!(error.contains("3d"), "{error}");
        assert_eq!(v.tab, Tab::View3d);
        let reply = request(&mut v, parse(r#"{"layers":{"Glass":false}}"#)).unwrap();
        assert_eq!(reply.answer["layers"][0], json!({"name": "Glass", "shown": false}));
    }

    #[test]
    fn problem_marks_are_set_reported_and_checked() {
        let mut v = opened();
        let reply = request(&mut v, parse(r#"{}"#)).unwrap();
        assert_eq!(reply.answer["problem_marks"], json!("all"));
        let reply = request(&mut v, parse(r#"{"problem_marks":"Warnings"}"#)).unwrap();
        assert_eq!(reply.answer["problem_marks"], json!("warnings"));
        assert_eq!(v.problem_marks, ProblemMarks::Warnings);
        assert!(reply.show);
        // A wrong name is refused before the seed is changed.
        let seed = v.seed;
        let error = request(&mut v, parse(r#"{"seed":"9","problem_marks":"errors"}"#)).err().unwrap();
        assert!(error.contains("all, warnings or off"), "{error}");
        assert_eq!((v.seed, v.problem_marks), (seed, ProblemMarks::Warnings));
        let reply = request(&mut v, parse(r#"{"problem_marks":"off"}"#)).unwrap();
        assert_eq!(reply.answer["problem_marks"], json!("off"));
        // The problems are still listed.
        assert!(reply.answer["problems"].is_array());
    }

    #[test]
    fn without_a_viewer_the_only_one_is_opened() {
        let mut v = ViewerState::new(one_source());
        let reply = request(&mut v, ViewerRequest::default()).unwrap();
        assert_eq!(reply.answer["viewer"], json!("Boxes"));
        let mut v = ViewerState::new(source());
        let error = request(&mut v, ViewerRequest::default()).err().unwrap();
        assert!(error.contains("Boxes, Odd"), "{error}");
        let error = request(&mut v, parse(r#"{"viewer":"Houses"}"#)).err().unwrap();
        assert!(error.contains("Boxes, Odd"), "{error}");
    }

    #[test]
    fn show_follows_what_the_request_changes() {
        let mut v = opened();
        for text in [r#"{}"#, r#"{"check":{"count":3}}"#, r#"{"texts":true}"#] {
            assert!(!request(&mut v, parse(text)).unwrap().show, "{text}");
        }
        for text in [
            r#"{"set":{"size":1}}"#,
            r#"{"seed":1}"#,
            r#"{"step":"next"}"#,
            r#"{"layers":{"Body":true}}"#,
            r#"{"view":"3d"}"#,
            r#"{"fit":true}"#,
            r#"{"camera":{"distance":3}}"#,
            r#"{"viewer":"Boxes"}"#,
        ] {
            assert!(request(&mut v, parse(text)).unwrap().show, "{text}");
        }
        assert!(!request(&mut v, parse(r#"{"seed":2,"show":false}"#)).unwrap().show);
        assert!(request(&mut v, parse(r#"{"show":true}"#)).unwrap().show);
    }

    #[test]
    fn a_camera_given_wins_over_the_fit() {
        let mut v = opened();
        // Size 3 is three times the bounds: the build fits again.
        let camera = ViewerCamera { yaw_deg: Some(0.0), pitch_deg: Some(0.0), distance: Some(0.5), target: Some([0.0, 1.0, 0.0]) };
        let reply = request(
            &mut v,
            ViewerRequest { set: parse(r#"{"set":{"size":3}}"#).set, camera: Some(camera), ..Default::default() },
        )
        .unwrap();
        assert_eq!(reply.answer["camera"], json!({"yaw_deg": 0.0, "pitch_deg": 0.0, "distance": 0.5, "target": [0.0, 1.0, 0.0]}));
        assert_eq!(reply.answer["bounds"], json!([[-1.5, -1.5, -1.5], [1.5, 1.5, 1.5]]));
        assert_eq!(reply.answer["triangles"], json!(8));
        assert_eq!(reply.answer["model_ms"], Value::Null);
        // Without a camera the fitted one is answered.
        let reply = request(&mut v, parse(r#"{"set":{"size":9}}"#)).unwrap();
        let r = 3f32.sqrt() * 0.5 * 9.0;
        let distance = reply.answer["camera"]["distance"].as_f64().unwrap() as f32;
        assert!((distance - 3.2 * r).abs() < 1e-3, "{distance}");
        assert_eq!(reply.answer["camera"]["yaw_deg"], json!(0.0));
    }

    #[test]
    fn the_answer_holds_what_is_shown_and_a_check_starts_at_once() {
        let mut v = opened();
        let reply = request(&mut v, parse(r#"{"check":{"count":500},"texts":true}"#)).unwrap();
        let a = &reply.answer;
        assert_eq!(a["viewer"], json!("Boxes"));
        assert_eq!(a["viewers"], json!(["Boxes", "Odd"]));
        assert_eq!(a["seed"], json!("0"));
        assert_eq!(a["layers"].as_array().unwrap().len(), 3);
        assert_eq!(a["stats"][0], json!({"name": "size", "text": "1 m", "number": 1.0}));
        assert_eq!(a["problems"], json!([]));
        assert_eq!(a["texts"], json!([]));
        assert_eq!(a["check"]["running"], json!(true));
        assert_eq!(a["check"]["done"], json!(0));
        v.tick(false, Duration::from_secs(5));
        let a = answer(&v, false);
        assert_eq!(a["check"]["done"], json!(500));
        assert_eq!(a["check"]["numbers"]["size"]["min"], json!(1.0));
        assert!(a.get("texts").is_none());
        request(&mut v, parse(r#"{"check":{"count":5,"from":"0x10"}}"#)).unwrap();
        assert_eq!(v.check.as_ref().unwrap().from, 16);
        request(&mut v, parse(r#"{"check":{"stop":true}}"#)).unwrap();
        assert!(v.check.as_ref().unwrap().stopped());
        assert!(request(&mut v, parse(r#"{"check":{"count":100001}}"#)).is_err());
    }

    use ferrite::core::viewer::{Viewer, ViewerEntry, ViewerOutput};
    use ferrite::serde::{Deserialize, Serialize};

    use super::super::{tests::GENERATION, Source};

    #[derive(Serialize, Deserialize, Default, Clone)]
    #[serde(crate = "ferrite::serde", default)]
    struct HouseSettings {
        preset: String,
        archetype: String,
        free: bool,
        width: f32,
    }

    /// Rows that depend on each other as the Houses viewer's do: the
    /// archetypes are the preset's (a new preset resets the archetype),
    /// and the width is read only until "free" is set.
    struct House;

    impl Viewer for House {
        const NAME: &'static str = "House";
        type Settings = HouseSettings;
        fn properties(s: &HouseSettings) -> Vec<Property> {
            let archetypes = if s.preset == "Flats" { vec!["", "Block", "Tower"] } else { vec!["", "Row"] };
            let width = Property::float("width", s.width);
            vec![
                Property::choice("preset", s.preset.clone(), vec!["".into(), "Terraced".into(), "Flats".into()]),
                Property::choice("archetype", s.archetype.clone(), archetypes.into_iter().map(String::from).collect()),
                Property::bool("free", s.free),
                if s.free { width } else { width.read_only() },
            ]
        }
        fn set_property(s: &mut HouseSettings, name: &str, value: PropertyValue) -> bool {
            match (name, value) {
                ("preset", PropertyValue::Text(v)) => {
                    s.preset = v;
                    s.archetype = String::new();
                }
                ("archetype", PropertyValue::Text(v)) => s.archetype = v,
                ("free", PropertyValue::Bool(v)) => s.free = v,
                ("width", PropertyValue::Float(v)) if s.free => s.width = v,
                _ => return false,
            }
            true
        }
        fn build(_: &HouseSettings, _: u64) -> ViewerOutput {
            ViewerOutput::default()
        }
    }

    fn house_source() -> Source {
        fn find(name: &str) -> Option<ViewerEntry> {
            (name == "House").then(ViewerEntry::of::<House>)
        }
        fn names() -> Vec<String> {
            vec!["House".into()]
        }
        fn generation() -> u64 {
            0
        }
        Source { find, names, generation, material: super::super::tests::material, assets: super::super::tests::assets }
    }

    #[test]
    fn set_reads_the_rows_again_after_each_value() {
        let mut v = ViewerState::new(house_source());
        // "width" is read only until "free" is set in the same request.
        request(&mut v, parse(r#"{"set":{"free":true,"width":7}}"#)).unwrap();
        assert_eq!(v.properties()[3].value, PropertyValue::Float(7.0));
        // "Tower" is one of the Flats' archetypes, not the Terraced ones'.
        request(&mut v, parse(r#"{"set":{"preset":"Terraced"}}"#)).unwrap();
        request(&mut v, parse(r#"{"set":{"preset":"Flats","archetype":"Tower"}}"#)).unwrap();
        assert_eq!(v.properties()[1].value, PropertyValue::Text("Tower".into()));
    }

    #[test]
    fn set_applies_in_the_order_the_viewer_lists_its_rows() {
        let mut v = ViewerState::new(house_source());
        // "archetype" sorts before "preset" in the JSON object; set first,
        // the preset would reset it.
        let reply = request(&mut v, parse(r#"{"set":{"archetype":"Block","preset":"Flats"}}"#)).unwrap();
        assert_eq!(reply.answer["properties"][0]["value"], json!("Flats"));
        assert_eq!(reply.answer["properties"][1]["value"], json!("Block"));
        // A name the rows never have is still an error that lists them.
        let error = request(&mut v, parse(r#"{"set":{"preset":"Terraced","colour":1}}"#)).err().unwrap();
        assert!(error.contains("no property 'colour'") && error.contains("preset, archetype, free, width"), "{error}");
        assert!(error.contains("before it"), "{error}");
    }

    #[test]
    fn a_request_in_the_frame_of_a_reload_builds_from_the_new_code() {
        let mut v = opened();
        let revision = v.revision;
        GENERATION.with(|g| g.set(g.get() + 1));
        // The tick has not run yet: the request sees the reload itself.
        request(&mut v, parse(r#"{"check":{"count":5}}"#)).unwrap();
        assert_eq!(v.revision, revision + 1);
        assert!(!v.dirty);
        // And the check it started is not stopped by the tick that follows.
        v.tick(false, Duration::from_secs(5));
        let c = v.check.as_ref().unwrap();
        assert_eq!(c.done, 5);
        assert!(!c.stopped());
    }

    #[test]
    fn the_message_is_english_whatever_the_language() {
        let mut v = opened();
        v.message = Some(super::super::ViewerMessage::SettingsReset);
        assert_eq!(answer(&v, false)["message"], json!("The viewer's settings no longer fit its script: defaults"));
    }

    #[test]
    fn an_error_after_a_change_says_the_change_stays() {
        let mut v = opened();
        let error = request(&mut v, parse(r#"{"seed":5,"view":"Nowhere"}"#)).err().unwrap();
        assert!(error.contains("before it"), "{error}");
        assert_eq!(v.seed, 5);
    }

    #[test]
    fn the_answer_lists_the_material_paths_with_their_parts() {
        use super::super::tests::{BODY_MATERIAL, BRICK};
        let mut v = opened();
        assert_eq!(answer(&v, false)["materials"], json!([]));
        BODY_MATERIAL.with(|m| *m.borrow_mut() = Some(BRICK.into()));
        let reply = request(&mut v, parse(r#"{"step":"next"}"#)).unwrap();
        assert_eq!(reply.answer["materials"], json!([{ "path": BRICK, "parts": 1 }]));
        BODY_MATERIAL.with(|m| *m.borrow_mut() = Some("assets/x.material.ron".into()));
        let reply = request(&mut v, parse(r#"{"step":"next"}"#)).unwrap();
        assert_eq!(
            reply.answer["materials"],
            json!([{ "path": "assets/x.material.ron", "parts": 1, "error": "no asset of the project has this file" }])
        );
        assert_eq!(reply.answer["problems"][0]["code"], json!("material"));
        assert_eq!(reply.answer["problems"][0]["level"], json!("warning"));
    }
}
