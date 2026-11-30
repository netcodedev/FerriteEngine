# Viewers

A viewer is something a project's scripts show in the editor's viewer
workspace: a generator's result for a set of settings and a seed, looked
at in 3D and on 2D pages, with its numbers and its problems, and checked
over many seeds at once. The game's "Houses" viewer shows house plans this
way. The script only returns plain data; the editor draws it, keeps the
user's choices and follows script reloads.

Code: `crates/engine/src/core/viewer.rs` (the trait and the data),
`crates/editor/src/editor/viewer/` (the workspace), the tool
`editor_viewer` (`crates/mcp/src/tools/catalog.rs`,
`crates/editor/src/editor/viewer/bridge.rs`).

## Writing one

A viewer is a type that implements `ferrite::core::viewer::Viewer` in a
top-level file of the scripts folder or a folder's `mod.rs`. The scripts'
build finds the line `impl Viewer for Name {` there and registers it; write
the type's bare name on that line (a path is read as its last segment, and
the type must be nameable as `<module>::Name`, defined or re-exported by
`pub use` in that file). A trait of the game's own called `Viewer` would be
registered too and fail to compile: the name is taken.

```rust
use ferrite::core::entity::component::{Property, PropertyValue};
use ferrite::core::viewer::{Viewer, ViewerOutput, ViewerStat};
use ferrite::prelude::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Default)]
#[serde(crate = "ferrite::serde", default)]
pub struct Settings {
    pub size: f32,
}

pub struct Boxes;

impl Viewer for Boxes {
    const NAME: &'static str = "Boxes";
    type Settings = Settings;

    fn properties(s: &Settings) -> Vec<Property> {
        vec![Property::ranged("size", s.size, 0.1, 20.0)]
    }

    fn set_property(s: &mut Settings, name: &str, value: PropertyValue) -> bool {
        match (name, value) {
            ("size", PropertyValue::Float(v)) if v > 0.0 => s.size = v,
            _ => return false,
        }
        true
    }

    fn build(s: &Settings, seed: u64) -> ViewerOutput {
        ViewerOutput {
            stats: vec![ViewerStat { name: "size".into(), text: format!("{} m", s.size), number: Some(s.size as f64) }],
            ..Default::default()
        }
    }
}
```

- `NAME` is shown in the Viewers menu and used by tools; it is unique (a
  second viewer of the same name is logged and left out).
- `Settings` is what the user sets, the seed aside. The editor keeps it as
  RON text per viewer name and never looks inside. Give the struct
  `#[serde(default)]`, so a field added by a reload keeps the others.
  `""`, `()` and text that does not parse mean the defaults; text whose
  field changed its type after a reload is replaced by the defaults and
  the workspace says so.
- `properties` are the rows of the parameter panel, in order:
  `Property::float`, `ranged` (a slider), `int`, `bool`, `text`, `choice`
  (a dropdown; choices are texts, not enums), `action` (a button: the
  editor sets it to `Bool(true)`), `.read_only()` (a label).
- `set_property` sets the row of that name, or returns false. It may change
  other settings too (a preset that resets the sizes); the editor reads the
  properties again afterwards.
- `build` is everything to show for the seed. It is pure: no scene, no
  GPU, the same output for the same arguments. It runs on the main thread
  whenever a setting or the seed changes; keep it under about 20 ms.
- `check` is the verdict alone, for the sweep over many seeds: no meshes,
  no pages. By default it is taken from `build` (`ViewerCheck::of`);
  override it when building meshes is expensive.

A panic in `build` or `check` is caught and kept quiet
(`diagnostics::quiet_panics`): one warning in the log, no crash report, no
dialog. It comes back as an Error problem with code `panic` whose text is
the message and its source line. A build that loops forever is not caught:
bound every loop.

## The output

`ViewerOutput` holds plain data; lengths are metres, colours sRGB bytes.

| Field | What the editor does with it |
|---|---|
| `layers` | The switches of the Layers section, in order (for a house: from the roof down). `shown` is the start; the user's switch is kept by layer name, per viewer, across seeds and builds. |
| `parts` | Triangle meshes, each in a layer (a layer name not listed is always drawn). Counter-clockwise seen from where they face, drawn single-sided. `opacity` 255 is opaque; less is see-through and drawn after every opaque part, grouped by value (use few values). Names are unique; keep to tens of parts, one part is one draw. `colour` is the part's plain colour; `material` may name a material asset instead (see below). |
| `lines` | Line sets in a layer and a colour, optionally drawn over the meshes (`on_top`). |
| `pages` | 2D drawings, one tab each (see below). A page may not be called "3d" in any case. |
| `stats` | Rows of the Numbers section; a stat with a `number` is kept as min, mean and max by the sweep. |
| `problems` | Errors, warnings and notes with a short stable `code`, one line of text, and where they are: a page (by index) with a point, and a point in 3D. Both are marked with a cross: errors red, warnings amber, notes smaller and grey. Which levels get crosses is the user's choice (Layers section, "Problems"). |
| `texts` | Longer plain text (a plan written out). Not drawn; `editor_viewer` returns it on request. |
| `bounds` | What Fit frames; `None`: the box round all parts. |

The 3D space is right-handed with +y up; the editor draws a 1 m floor grid
at y = 0. Its orbit camera's eye is
`target + distance * (sin yaw * cos pitch, sin pitch, cos yaw * cos pitch)`:
yaw 0 looks from +z towards -z, a positive yaw moves the eye towards +x, a
positive pitch looks down from above. It starts at yaw 35 and pitch 25:
something whose front faces +z shows its front and its +x side.

A page is in metres with x to the right and y down the screen. `min..max`
is what Fit shows. Rects are drawn in the order listed (a later one covers
an earlier one), then lines (1, 2 or 3 pixels wide), then labels (centred
on `at`, one line, in the small font if `small`; a label wider on screen
than `fits` metres is hidden, 0 shows it always).

**What the editor checks before it draws.** Meshes go to the GPU as they
are, and an index beyond the positions is undefined behaviour in the
driver. So every output is checked once when it is built
(`viewer::checked`): a part with a triangle index outside its positions, a
position that is not finite, or a name another part has is left out with
an Error of code `mesh`; a page named "3d" is left out with an Error of
code `page`. Problems that pointed at a page left out lose their page.
Missing normals and texture coordinates are allowed.

**Materials.** A part's `material` names a material asset by its source
path, relative to the project, as the asset browser shows it:
`Some("assets/materials/brick_red.material.ron".into())`. The part is then
drawn with that material (its graph, parameters and textures, built by the
same loader that draws every model's material slots); `None` draws it in
`colour`. Texture coordinates are taken as they are: write them in metres
(derived from the positions, e.g. along a wall and up), and a material's
textures repeat as its own `uv_scale` says (1: once per metre). `opacity`
applies to a part with a material as to one without (glass).

Every distinct path is resolved once per build, with the output's check:
a path that is no asset of the project, an asset that is not a material
(a material graph, a texture), or a material file that cannot be read
leaves its parts in their `colour` and adds a Warning of code `material`
naming the path, how many parts it concerns and why. Warnings do not fail
the seed check, and the check (which runs the viewer's `check`, not its
`build`) does not resolve materials at all.

The materials follow the asset database's change counter
(`material::asset::generation`): when a material is saved in the material
editor, changed on disk, made or removed, the paths are resolved again,
the `material` warnings replaced and the materials put on the model
again, without building the output again or stepping the seed. Parts that
name other materials (another seed, another setting) come with a new
build, as everything else does.

## Reloading

The editor keeps no function of a viewer across frames: it keeps the
viewer's name, the settings texts, the seed, the user's switches, camera
and tab, and the last output (plain data). Every frame the state compares
`script::generation()`, which counts script installs. After a reload it
stops a running sweep and, while the workspace is shown, builds the same
seed with the same settings again from the new code; the status bar says
"Viewer built again with the new scripts". While another workspace is
shown nothing is built until the workspace is opened or a tool asks. A
failed script build keeps the old library and the old picture. A viewer
the new scripts no longer offer keeps its state and the header says so;
when it returns, so does its picture. Statics a viewer keeps as caches are
released through `script::on_unload`. An engine rebuild needs an editor
restart, as for every script.

## The workspace

The Viewers menu in the toolbar lists the registered viewers (it is hidden
when there are none) and opens one in the viewer workspace. It is not
available in play mode. Escape or Back to scene at the left of the
header goes back to the scene.

The left column:

- **Viewer**: which one (when there are several) and the seed: previous,
  the seed as text (decimal or `0x` hex), next, random.
- **Parameters**: the viewer's properties.
- **Layers**: first "Problems", which problems get crosses in the 3D view
  and on pages: all (the default), warnings and errors, or off. It holds for
  every viewer and filters only the crosses: the Problems section still
  lists them all, and a click on one still opens its page. Then a switch per
  layer.
- **Check seeds**: how many (500 unless changed), Check or Stop. While it
  runs, its progress; then whether all passed, how many failed, or where
  it stopped; the problems by code (a click shows that code's first seed),
  a button per failing seed with its first error (the first 200), the
  count per tag value and min / mean / max per number.
- **Numbers**: the output's stats, then the build time, the time to make
  and upload the model, and the triangles.
- **Problems**: errors in red, warnings in amber, notes muted. A click on a
  problem with a page opens that page centred on its point.

Rows are made again only when their shape changes (another viewer, other
property names, layers or stats, another number of problems, a check
started or finished); values follow every frame, so stepping seeds keeps
the focus and the scroll position.

The view has a header with Back to scene (as Escape), the title (viewer
and seed, or a message), a tab per page after "3D", and Fit; below it the 3D view or the page; below
that a line of hints.

| Input | 3D | Page |
|---|---|---|
| Left drag | turn | pan |
| Shift + left drag, middle or right drag | move the target | pan |
| Wheel | closer, farther (0.3 m to 500 m) | zoom about the cursor (4 to 400 pixels a metre) |

| Key | Does |
|---|---|
| Left / Right | previous / next seed; with Shift by 10 (held keys repeat) |
| R | random seed |
| Tab, Shift+Tab | next, previous tab |
| 1 to 9 | switch layer n |
| PageDown | hide the first shown layer that has parts (for a house: one storey down) |
| PageUp | show the last hidden layer with parts above the first shown one (one storey up) |
| F, Home | fit |
| Ctrl+R | rebuild the scripts |
| Escape | back to the scene |

A focused text field takes its keys first: typing a seed steps nothing.

The 3D camera is fitted on the first build of a viewer and again only when
the bounds grow or shrink by more than a factor of two, keeping yaw and
pitch: stepping seeds of one size keeps the camera where the user put it.
A page is fitted when it is first shown and whenever its `min..max`
changes; switching between pages of one size keeps the pan and zoom.

**What is kept.** The project file keeps only which viewer was open and
each viewer's settings texts (`EditorSettings::viewer`; left out while no
viewer was ever opened). Seed, tab, layer switches, the problem marks and the 3D camera are
kept per machine in `<project>/.ferrite-cache/editor/viewer.ron`, which
git ignores: a seed step or a camera drag never rewrites the project file.
Both are read when the editor starts; nothing is built until the viewer is
opened or a tool asks, and the first build keeps the restored camera.
Without the machine's file (a fresh checkout, a deleted cache) the first
build fits the camera.

## The seed check

Check runs the viewer's `check` on seed after seed from the seed shown,
in slices of 4 ms per frame, also while another workspace is shown. A seed
fails when one of its problems is an Error. The check counts per problem
code the seeds that had it (and keeps the first 20), keeps the first 200
failing seeds with their first error, counts tag values and keeps min,
mean and max of every number over the seeds that reported it. It stops when it is done, when it is stopped,
when the scripts are reloaded, and at the first seed whose check panicked
(code `panic`: the code is broken, not the seed; that seed counts as
failed).

## The tool `editor_viewer`

One tool drives the workspace and reads it (see
[mcp-server.md](mcp-server.md)). Every field is optional; a request with
none only reads. They are applied in this order:

1. `viewer`: open it. Left out with none open: the only registered viewer;
   with none or several, an error that lists them.
2. `set` (property name to value: number, true or false, or text; an
   action is pressed with `true`). The values are set in the order the
   viewer lists its rows (a JSON object has no order), and each is
   checked against the rows as they are after the one before: a preset and
   one of its archetypes, or "size by seed" off and a width, go in one
   request. Then `seed` (decimal or `0x` text, or a
   whole number up to 2^53), then `step` (`next`, `previous`, `random`).
3. The output is built if anything changed.
4. `layers` (layer name to shown) and `view` (`"3d"` or a page's name),
   checked against the new output: an unknown name is an error that lists
   the valid ones and stores nothing. `problem_marks` (`"all"`,
   `"warnings"` for warnings and errors, or `"off"`) sets which problems
   get crosses, as the panel's "Problems" choice; a wrong name is refused
   before anything else is done.
5. `fit`, then `camera` (`yaw_deg`, `pitch_deg`, `distance`, `target`; the
   fields given overwrite the orbit): a camera given always wins over the
   fit. To stand inside a room, give a `target` in the room and a small
   `distance`.
6. `check`: `{count, from, stop}` starts a check of `count` seeds (at most
   100000) from `from` (default: the seed shown), or stops one. It never
   waits; later calls read it.
7. The answer; `texts: true` adds the output's texts.

An error in a step leaves the changes of the steps before it in place and
says so. `show` says whether to switch to the workspace; by default a
request that names `viewer` or changes what is shown does, one that only
reads or only concerns `check` does not. In play mode the workspace is
never switched and the answer carries a `note`.

The answer holds `viewer`, `viewers`, `seed` (as text: a `u64` does not
fit a JSON number), `properties`, `view` (the tab drawn), `pages`,
`layers`, `problem_marks`, `camera`, `bounds`, `stats`, `problems` (all of
them, whatever `problem_marks` says), `materials`, `build_ms`,
`triangles`, `model_ms`, `message`, `note`, and `check` once one was
started. `model_ms` is `null` until the editor has made the model of the
output, which happens in the next frame while the workspace is shown.
`materials` lists each distinct material path the parts name, in path
order, as `{"path", "parts"}` (how many parts name it), with `"error"` (why)
for one that is not used and whose parts are drawn in their colour.

Pictures come from `viewport_screenshot` (source `viewport`) after the
answer: the whole view panel with its header, tabs and hint line. Switch
`editor_agent_control` on first, since the tool changes what the user is
looking at. The scene camera is never touched.

```jsonc
{"tool": "editor_viewer", "arguments": {"viewer": "Houses", "set": {"preset": "Terraced"}, "seed": 17, "view": "Ground floor"}}
{"tool": "viewport_screenshot", "arguments": {"source": "viewport"}}
{"tool": "editor_viewer", "arguments": {"view": "3d", "layers": {"Roof": false}, "camera": {"target": [0, 1.6, 2], "distance": 0.5, "yaw_deg": 0, "pitch_deg": 0}}}
{"tool": "editor_viewer", "arguments": {"check": {"count": 2000}}}
{"tool": "editor_viewer", "arguments": {}}   // later: check.running, failed, codes, tags, numbers
```
