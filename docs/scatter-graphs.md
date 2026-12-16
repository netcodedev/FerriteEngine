# Scatter graphs: plan

Status: plan (2026-11-21), nothing built yet. Name: Scatter Graph (not
"PCG", which is Unreal's term).

## Why

The world looks good but empty (wishlist item 3, 2026-11-18): no grass, few
stones, no bushes. The wish is a system like Unreal's procedural foliage:
rules the user puts together themselves, filters on the points (slope,
height, ...), and adjustments on the output (random rotation, scale, ...).
First user: grass from `lowpoly_grass_link_in_description.glb`.

## What exists today

`terrain/scatter` already scatters models over the terrain:

- A terrain has **layers**: model (asset or file) + density (attempts per
  hectare, max 200) + tag. Saved in the scene file (`ScatterLayerData`).
- Per **chunk (128 m)** and layer, `scatter_spots` draws `attempts` random
  spots from a hash of (column, salt), so they are deterministic.
  `planting.rs` asks the terrain source on 2 worker threads:
  `surface_height` and `scatter_chance(tag, x, y, z)`. The demo's
  `scatter_chance` knows water, roads, towns, power-line corridors and the
  biome's vegetation.
- `ScatterInstances` draws them instanced per (variant, LOD), culled in
  cells; models get trimesh colliders (trees can be felled, `removed`).
- `far_scatter` draws impostors on the same spots beyond the loaded chunks.
- The PBR material already cuts out alpha < 0.5 (foliage cards).

What is missing for grass and a rule system:

1. **Scale.** Trees: ~20 per hectare. Grass: several per m² — 30 000+
   per chunk. Planting that over every loaded chunk, with colliders and
   impostors, is far too much. Grass is only needed within ~50–80 m.
2. **Rules.** The only rule is "chance from the game's source × density".
   There is no slope or height filter, no scale/tilt, no "no grass under
   rocks", no evenly spaced points (random spots clump and leave gaps).
3. **Look.** No wind, no double-sided drawing, no fade-out at the edge of
   the range, no colour match with the ground.

## The idea

A **scatter graph** is an asset (`*.scatter.ron`, next to `*.clip.ron`):
a small graph of nodes that turns a piece of ground into placements. The
terrain gets a list of graphs (as it has layers today). The graph is pure
data and its evaluation a pure function of (graph, seed, cell, terrain
source), so the result is the same every time and can be cached or saved
later (see chunk persistence: generation may get slower, runtime may not).

### Nodes (v1)

Points flow from top to bottom; every point carries position, normal,
slope, height, a density value 0..1 and a random seed.

**Sources** (make points)

- `Surface points` — evenly spread points on the ground of the cell:
  jittered grid (spacing in m, jitter 0..1); optional minimum distance
  (Poisson-like). Replaces the clumpy random spots for dense things.
- `Random points` — today's behaviour (attempts per hectare), for sparse
  things like trees, so existing worlds keep their tree spots.

**Filters** (drop points or lower their density)

- `Slope` — keep between min/max degrees (soft edge).
- `Height` — keep between min/max world height (soft edge).
- `World chance` — multiply by the game's `scatter_chance(tag)`: water,
  roads, towns, biomes stay the game's knowledge, written once.
- `Noise` — multiply by a noise mask (scale, threshold, contrast): patches
  and clearings instead of an even carpet.
- `Density cut` — keep a point if its density > its random number (the
  step that turns soft values into "there or not").
- `Biome` — keep points in the biomes it lists, each with a weight 0..1
  (2026-12-01): the density is multiplied by Σ weight × share of that
  biome at the point (`TerrainSource::scatter_biome_weight`), at most 1,
  so species blend at biome borders. "Oaks: Forest 1, Plains 0.15" is one
  node. Older files name one `biome` (weight 1) and still load; the first
  edit turns them into the list.
- `Keep away from` — drop points near the output of another graph or node
  (radius): no grass in rocks, bushes not inside tree trunks.

**Transforms** (change the points)

- `Rotate` — random yaw range; tilt with the ground normal (0 = upright,
  1 = fully along the slope); random extra tilt.
- `Scale` — random uniform range, optional extra height range; scale by
  density (thinner at the edge of a patch: smaller).
- `Offset` — move along the up axis (sink rocks into the ground).

**Output**

- `Spawn mesh` — model asset, variants with weights, **range** (near:
  only within N m of the camera; far: like today's trees, whole loaded
  world + impostors), **interactive** on/off, cast shadows on/off, wind
  amount.

Graphs are evaluated off the main thread on the existing planting workers.

### Interactive or looks only (2026-11-30)

`interactive` on a spawn mesh says whether its models are part of the
game. Unset, landscape outputs are and detail outputs are not.

- **Interactive** (trees, rocks, sticks to pick up): colliders within 64 m
  of the camera, felling and taking (by layer salt and position, so every
  peer finds the same one). A dedicated server (headless) works them out
  on the CPU.
- **Looks only** (grass, flowers): no colliders, nothing kept but the
  packed instances. Of no concern to a server.

Where there is a GPU (not on a dedicated server), dense outputs are laid
out by a compute program, interactive or not (`graph::gpu`,
`scatter::generate`): a worker bakes the ground the graph reads (height,
chances, biomes, distances, noise, colour) every 0.5 m, the GPU lays the
points with the very same random numbers as `evaluate` and reads the
ground between the samples. Points come out where `evaluate` puts them;
heights within millimetres, and where a mask fades a point at its very
edge may go the other way. Sparse outputs (a few trees per chunk) stay on
the CPU, which is quicker for them, and so do graphs with
`KeepAwayFrom`, which looks at other points.

### Biome-dependent placement (2026-12-01)

Black Start's foliage packs (oak, maple, birch, pine, fir, bushes, lilac,
grass, clover, daisies, undergrowth) are placed by biome: one chain per
species, each starting with a weighted `Filter: Biome`, and an
`Output: Spawn mesh` whose `variants` list says how often each variant of
the pack is planted (e.g. many large oaks, few saplings; only the dry grass
clumps on the steppe).

- `SpawnMesh::variants`: `[(name, weight)]`; listed variants by their
  weight relative to each other, unlisted ones never; empty = all alike.
  Ignored when the asset reference names one variant (`part`).
- The pick per spot is `VariantPick` (`terrain/scatter/model.rs`), used
  for near instances, colliders, felling and far impostors alike. Without
  weights it is the old `pick_variant_index`, so existing worlds keep
  their trees.
- Inspector: `Filter: Biome` shows a weight slider per biome of the loaded
  world (`biome <name>`; 0 = not listed); `Spawn mesh` one per variant of
  its model (`variant <name>`; all at 1 = alike). The MCP edit tool sets
  the same names.

### Two ranges: detail and landscape

- **Landscape** outputs (trees, big rocks) work as today: per chunk, with
  colliders, felling and far impostors. The existing layers become graphs
  of `Random points → World chance → Density cut → Rotate → Spawn mesh`.
- **Detail** outputs (grass, flowers, pebbles) live in small cells
  (16 m × 16 m) in a ring around the camera, up to the output's range
  (default 60 m). Cells are planted as the camera comes close and
  dropped as it leaves; no colliders, no impostors. Past ~80 % of the range
  the instances shrink to nothing (no hard edge where grass pops).
  The ground's own texture carries the green further out.

### Drawing grass

- Double-sided (no back-face culling) for detail outputs, with the
  normal facing the camera side so both sides are lit.
- Alpha cut-out (exists), never alpha blending: the GLB's materials are
  `BLEND` and are read as cut-out.
- Wind: a vertex sway in the scatter vertex shader, stronger towards the
  top of the model (by local height), phase from world position; one
  global wind direction + strength (later from the weather).
- Ground tint: the base of the blade takes on the terrain colour under it
  (optional, per output), so grass matches dry or lush ground.
- Shadows: off by default for grass (cost), on for bushes and rocks.

**What grass costs the GPU** (measured 2026-12-16, editor, High, the
meadow of Black Start, RTX 4070 Ti): ~2.7 ms of 10.4, in the depth
prepass and the shading pass alike. It is bound by its triangles, not its
pixels: at a quarter of the pixels it still took 2.35 ms; the wind
changes nothing. About 1.6 ms of it lies within 60 m (three layers of
grass on top of each other there), 1.0 ms from 60 to 190 m.

Two things cut it, with the picture as it was:
- **Far tier of quads** (`far_cards` on a model asset, "Far tier" in the
  asset inspector; `terrain/scatter/far_lod.rs`): a variant with a single
  tier gets a second one at load, each alpha card of it a quad of four of
  its own corners (the four spanning the most texture), so the clump of
  31 triangles has 14 beyond `LOD_DIST_NEAR`. On for `grass.glb`:
  −0.8 ms at the meadow, −0.4 at the village. The quads keep 80 % of the
  cards' trimmed area, the rest mostly transparent margin; screenshots
  differ in under 0.2 % of the pixels.
- **Thinning out costs nothing** where scatter is culled on the GPU
  (`cull`): what the `Thin` fade takes away is left out there, so its
  vertices never run (in the vertex shader it only shrank to nothing).
  `Shrink` keeps the full geometry to the range's end. The meadow's
  layers thin out since 2026-12-16: −0.25 ms at the meadow, −0.3 at the
  village.

**Structure** (because graphs branch, decided 2026-11-21)

- `Merge` — joins the points of several inputs.
- `Split` — sends points above / below a density or random threshold
  down two outputs (e.g. 80 % grass, 20 % flowers from the same points).
- A graph may have several `Spawn mesh` outputs.

### Editing: node editor (decided 2026-11-21)

A graph asset opens in its own editor tab (like the clip editor), built
in `ferrite-ui`:

- canvas with pan and zoom, grid;
- nodes as boxes with input pins on the left and output pins on the right,
  coloured by what flows (points; later maybe numbers/masks);
- drag from a pin to a pin to wire; a wire into an occupied input replaces
  the old one; only type-matching pins connect, no cycles;
- right-click (or Space) opens a searchable "add node" menu; Delete
  removes; box select, drag to move, copy/paste, undo/redo through the
  editor's existing undo;
- the selected node's properties in the inspector;
- each node shows its point count from the last evaluation (cell under
  the camera), so a filter that drops everything is seen at once.

Edits replant after the same short delay as today. Node positions are
saved in the asset (editor-only data).

Debug views (from the editor's debug menu), showing what is really
planted, never plan data:

- point density per graph as a colour on the ground;
- counts per output and cell, time per cell in the profiler.

## The grass model

`~/Downloads/lowpoly_grass_link_in_description.glb` (Sketchfab, 1.3 MB):

- 6 meshes: 3 flat cards (6–8 vertices) and 3 clumps (60–104 vertices),
  each ~1–2 m across in the file; 2 PNG textures.
- Materials `BLEND` + double-sided → read as cut-out (see above).
- The meshes lie in a Z-up frame and the file turns them with a node
  transform; the engine's model loader does not apply node transforms
  (`PreTransformVertices` is off), so the grass may come in lying flat.
  First step checks this; fix at import (bake node transforms for
  scatter models) rather than in the file.
- Licence **CC-BY-4.0**, author Atrikumar Das: needs a credit line in the
  demo (credits file / about screen).
- Scale: the clumps are ~1 m tall in the file, too tall for grass; the
  graph's `Scale` node (e.g. 0.3–0.6) handles that.

## Rules and how each is checked

| Rule | Check |
|---|---|
| Same world, same placements, every load | test: evaluate a graph twice and on two threads → identical |
| Existing tree/rock worlds keep their spots | test: old layer → converted graph gives today's `scatter_points_at` points |
| No grass on water, roads, in towns, under power lines | `World chance` uses `scatter_chance`; test on the demo source at known road/water points |
| Slope / height filters do what they say | unit tests with a flat and a 45° test source |
| `Keep away from` respects the radius | unit test |
| Detail cells only within range; dropped when leaving | test with a moving camera; instance count bounded |
| No frame spikes from planting | planting stays off the main thread; profiler: frame time while flying fast over grass |
| Looks right in the real demo | editor screenshots taken by me, not plotted data; the user flies around |

Budget to aim for (to measure, not promised): grass within 60 m at
~2 instances/m² is ~22 000 instances in view, a few draw calls per cell
and variant; frame cost of grass < 2 ms on the user's machine.

## Steps

1. **Import the grass.** Done 2026-11-21, differently than planned: the
   file is fixed, not the engine. Baking node rotations alone would not
   have been enough: the engine finds variants by LOD names, and the
   Sketchfab file has none, so all six meshes would have become one
   variant, stacked. `tools/grass_model.py` (demo, Blender headless)
   bakes the node chain, centres each mesh on its base and writes
   `assets/models/grass/grass.glb` with six variants `grass_card_1..3`,
   `grass_clump_1..3` (each `<name>_LOD0`). Scatter pipelines already
   draw both sides (`Cull::None`) and cut out alpha < 0.5; the sidecar
   marks the materials as foliage (no collision). Credit in the demo's
   `CREDITS.md`. Checked in a scratch project's editor (asset preview
   and as a terrain layer): upright, blades cut out cleanly. Later
   (engine): name-free multi-mesh packs as variants, node rotations.
2. **Graph data + evaluation** (engine). Done 2026-11-21:
   `terrain/scatter/graph/` — `ScatterGraph` (nodes with stable ids,
   wires pin to pin, `problems()` finds broken wires, doubly wired
   inputs and cycles), `evaluate(graph, ground, rect)`, and the asset
   kind `ScatterGraph` for `*.scatter.ron` files (imported into
   `assets/scatter/`). Sources lay points on world-wide structures (a
   grid; the columns' `scatter_spots`), so cutting the ground into cells
   changes nothing and `Keep away from` looks past a cell's edge by its
   radius. Points whose density falls to 0 are dropped. `Ground` is what
   a graph asks of the world (height, chance); every `TerrainSource` is
   one. The ground's normal is only sampled where a node needs it
   (`Slope`, `Rotate` with `align`). Tests: 13 in `graph/tests.rs` plus
   the import test, covering the rules table. Left out for now: the
   minimum distance of `Surface points`, and `Keep away from` another
   graph (it works within one graph).
3. **Layers → graphs**: terrain holds graphs; old scene layers load as
   generated graphs (no change to existing worlds); far scatter reads
   landscape outputs as before.

   Design (2026-11-21):
   - **No new scene field.** A scatter layer's asset may now be a
     scatter graph instead of a model; the scene stays
     `scatter: [(asset: ..., density: ...)]`. A model layer becomes
     `ScatterGraph::from_layer` inside (density and tag as before); a
     graph layer loads its file and the models of its outputs. The
     inspector shows density and tag only for model layers; the scatter
     asset picker offers graphs too.
   - **One spec per landscape output.** `ScatterSpec` carries the graph,
     the output node and a salt (a model layer keeps its old salt, so
     felled trees and spots stay; a graph layer's outputs get the layer
     salt mixed with the node id). Detail outputs plant nothing until
     step 4.
   - **Near.** The planting workers evaluate the graph on the chunk's
     column and keep the output's placements inside the chunk's height
     band (as `scatter_points_at` did). Instances draw the full
     placement (tilt, scale); colliders take position and tilt, not the
     scale (noted limit: scaled landscape models collide at size 1).
   - **Far.** `far_scatter` evaluates each landscape output per column
     on a `FarGround`: heights from the horizon grid, chance from
     `far_scatter_chance`, thinned with distance inside `chance` (before
     the costly lookup, as now), and once more on the output for graphs
     without a `World chance`. Impostors take yaw and the height scale.
   - **As built** (2026-11-21): as designed. Graph node ids are written
     as plain numbers (`id: 0`, `node: 2`), found when writing a graph by
     hand. Checked: the old-vs-new tests pass bit for bit; in the demo
     editor the culling counts at the start view are exactly those of
     the editor before the change (scatter cells 989 of 3622 drawn); a
     hand-written graph layer (random points, slope, tilt, 2–4x scale)
     planted leaning, scaled grass in a scratch project.
   - **Checks.** A test keeps the old far placement loop as a reference
     and compares it with the new one bit for bit for a converted layer;
     the planting job is compared with `scatter_points_at`; the existing
     far, felling and planting tests keep passing; then a look at the
     demo in the editor (same trees as before).
4. **Detail range**: camera ring of 16 m cells, planting on the workers,
   shrink-out at the edge, no colliders/impostors.

   Design (2026-11-21):
   - **Cells of 32 m, not 16.** Every cell is its own set of draws (one
     per variant and pass); at 60 m range 32 m cells are ~16 instead of
     ~50, a third of the draw calls. Planting a 32 m cell is ~2000
     points for grass at 0.7 m spacing, fine on a worker.
   - **Which cells.** Per detail output, every cell whose square comes
     within its `distance` of the camera (xz). A cell is dropped only
     when it is a cell's width further out, so walking along an edge
     does not plant and drop the same cell again and again.
   - **Where they live.** A cell's placements are split by height among
     the loaded chunks of its column, as a `ScatterInstances` component
     on each (marked with the cell, no colliders), so every pass that
     draws the landscape models draws them too and they go with their
     chunk. The landscape sync leaves components with a cell alone.
   - **Planting.** The same workers: a cell job evaluates the graph on
     the cell's square; the result is kept while the cell is wanted, so
     the column's chunks loading later take theirs from it. At most a
     few cells are added per frame.
   - **Shrink-out.** The instance vertex shader shrinks a detail instance
     about its base from 80 % of the range to nothing at the range (a
     uniform with the eye and the range; 0 for landscape instances), in
     every pass, so shadows and depth match.
   - **Shadows.** An output with `shadows: false` is left out of the
     shadow maps (still in the depth prepass); now for landscape
     outputs too.
   - **As built** (2026-11-21): as designed; the terrain's inspector
     shows "detail: N models in M cells". In the demo (scene
     `grass_check`, a first `Meadow` graph: 0.6 m grid, noise patches,
     slope ≤ 30°, world chance "grass", scale 0.35–0.7) a ring of 60 m
     holds ~23 500 tufts in 22 cells; frame 9.4 ms on average (GPU 7.1
     ms), from ~7.4 ms without. One cell of that graph takes ~20 ms to
     work out on the demo's world (release build). Seen from above the
     grass hardly shows: it is much darker than the ground (step 5).
   - **Checks.** Tests: the wanted cells for an eye and range, the drop
     margin, a cell's placements split over chunks lose and double
     nothing. Then grass in the demo editor: density, edge, frame time.
5. **Grass drawing**: wind sway, double-sided, ground tint, shadow switch.

   Design (2026-11-21), after looking at the grass in the demo:
   - **Double-sided** is already there (scatter pipelines draw both
     sides; `shadePbr` turns a back face's normal around). The shadow
     switch came with step 4.
   - **Why the grass is dark:** the texture's blades are dark olive
     (sRGB ~72, 81, 42), and a card's normal points sideways, so a high
     sun barely lights it. Two settings per `Spawn mesh`:
     `normals_up` (0..1) bends the shading normal towards the sky, so
     the blades are lit like the ground they stand on; `tint` (0..1)
     takes on the ground's colour.
   - **Tint.** `Ground::tint(x, z)` (default white) comes from the new
     `TerrainSource::scatter_tint`; the demo answers with the same biome
     tint its terrain shader puts on the grass texture, so the tufts turn
     dry or lush with the ground under them. Worked out per placement
     (only for outputs with `tint` > 0) and carried in the instance's
     matrix: its bottom row is always (0, 0, 0, 1), so it holds the tint
     (minus one) and the vertex shader puts the row back. No new vertex
     layout. The shader multiplies the albedo (`pbrTint`, a global
     `shadePbr` reads, white unless set).
   - **Wind.** One wind for the world for now (direction and strength;
     later from the weather), and the time, as uniforms; per draw the
     output's `wind` (0..1). A vertex moves along the wind by the square
     of its height in the model, swaying with two sines and slow gusts
     that roll across the ground. Same in every pass.
   - **As built** (2026-11-21): as designed, plus one fix found in the
     editor: the wind's time is set once a frame (`set_wind_clock`).
     Read per draw, it moved the blades a little between the depth
     prepass and the shading pass, which then missed most blade pixels,
     and the ambient occlusion drew them as black shapes. The demo's
     `scatter_tint` is its terrain shader's `grassTint`. With the meadow
     at `tint` 1, `normals_up` 0.6, `wind` 1 the tufts take on the
     ground's colour; frame 9.2 ms (GPU 7.3 ms); two frames a second
     apart differ in ~2 % of the grass pixels, not on bare ground.
   - **Checks.** Tests for the tint packing (matrix round trip, landscape
     instances untouched) and that `tint` 0 asks the ground nothing; then
     a look at eye level in the demo, and the frame time.
6. **Node editor**: graph asset in the asset browser, opens in its own
   tab (canvas, pins, wires, add menu, undo), properties in the
   inspector, point counts on the nodes, debug views. MCP tools to
   create/edit graphs (add node, connect, set property), so I can build
   and test graphs too. The biggest step; split into canvas + display
   first, then editing.

   Design (2026-11-21), from a look at the editor (no docking; three
   workspaces of panels; the animation graph's `NodeCanvas` already pans,
   zooms, drags nodes and links them; no undo anywhere yet):
   - **A fourth workspace, `ScatterGraph`.** Opening a scatter graph
     asset (double-click in the browser, Edit, `editor_open_asset`)
     loads it into `EditorState::scatter` and switches to it: the canvas
     in the viewport's place, the node inspector where the asset
     inspector sits (hierarchy and inspector together), the asset
     browser below.
   - **Editing model in the engine** (`graph/edit.rs`, tested without a
     window): add, remove, move, wire (an input that takes one wire gets
     the new one; no circles), unwire, copy, paste, every node setting as
     `Property`s, and `GraphHistory` (whole-graph snapshots; one step per
     edit, one per drag).
   - **Canvas** (after `NodeCanvas`): grid, pan (empty space, right or
     middle drag), zoom about the cursor, nodes as boxes with a title, a
     line of their main settings and the point count; input pins on the
     left, output pins on the right (named when there are several);
     wires as curves from output to input. Drag a node to move it (with
     the others selected); drag from an output pin to an input pin to
     wire; drag a wire's end off an input to take it out; click a wire
     to select it. Ctrl+click adds to the selection, a drag on empty
     space with Shift draws a selection box. Delete, Ctrl+C / Ctrl+V,
     Ctrl+Z / Ctrl+Y (or Ctrl+Shift+Z), Ctrl+S. Right-click or Space on
     empty canvas opens the add menu at the cursor: the node kinds, cut
     down by what is typed, arrows and Enter to pick. Header: back,
     title (with a dot when unsaved), add, fit, undo, redo, revert, save.
   - **Inspector**: the selected node's settings, built from
     `NodeKind::properties` like the entity inspector does for
     components; a `Spawn mesh` gets a "Choose model" button (the model
     picker). With nothing selected: the graph's problems, if any.
   - **Point counts.** On a thread of its own, the graph is worked out
     for the detail cell (32 m) under the editor camera whenever the graph
     or that cell changes; each node shows how many points it put out
     there ("—" while it works, the error if the graph is broken).
   - **Save** writes the file and bumps the asset's revision, so the
     terrain replants with the new rules.
   - **MCP.** `scatter_graph_read` (nodes, wires, settings, problems,
     counts) and `scatter_graph_edit` (a list of operations: add, remove,
     move, connect, disconnect, set, save), applied to the open copy
     if the asset is open in the editor, else to the file.
   - **Checks.** The editing model's tests; then the editor: open the
     meadow, screenshots of the canvas, edits by MCP and by hand, undo,
     save, and the grass in the scene following the saved change.
   - **Preview** (asked for by the user on 2026-11-21 while this was
     built: "beides, ansicht umschaltbar"): the right column shows a
     square preview, switchable between **3D** (the world drawn from the
     editor camera into that square) and **Map** (a dot per model of each
     output on the 32 m cell under the camera, the camera as a cross, a
     legend with the counts). The world plants the graph *as edited*:
     the editor hands the terrain its copy (`Scatter::preview_graph`)
     whenever the rules change; leaving the workspace hands the saved
     graph back.
   - **As built** (2026-11-21): as designed, with these MCP tools:
     `editor_scatter_graph_read` and `editor_scatter_graph_edit`. Checked
     in the demo editor: the meadow opens as eight nodes with their
     counts (2845 points → 1080 tufts on the cell); an MCP edit of the
     Scale node shows at once on the node ("×1.5–2.5"), in the 3D preview
     and as an undo step; reverting it leaves the graph unsaved-free.
     Not checked by me (needs clicks in the window): dragging, wiring by
     mouse, the add menu, box select, the Map view.
   - **Round two** (user's feedback, 2026-11-21), design:
     1. *Live preview did not change:* the planting workers keep a cell's
        placements under (cell, salt); a changed graph keeps its salt, so
        the replanted cells took the old placements. Keys get the graph's
        fingerprint (a hash of its RON), chunks and cells alike.
     2. *Clearer names:* labels by role: "Source: …", "Filter: …",
        "Transform: …", "Flow: Merge/Split", "Output: Spawn mesh". MCP takes
        the label with or without its role.
     3. *Fly the camera in the 3D preview* as in the scene's viewport
        (right mouse + WASD): the editor hands the viewport the events over
        the preview (no picking, no gizmos) and keeps it updated there.
     4. *Points to see:* the counting run keeps every node's points on the
        cell (`evaluate_traced`). Shown as short upright ticks in 3D and
        crosses on the map: nothing selected: the outputs, one colour each;
        a filter selected: kept (green) and dropped (red) of what came in,
        "Keep away from" also what it keeps away from (blue); Merge: by
        input; Split: by output; sources and transforms: their points.

     As built (2026-11-21): as designed. Checked in the demo editor: an
     MCP edit of the Scale node shows bigger tufts in the 3D preview at
     once; with nothing selected the output's points stand as green
     ticks; with "Filter: Noise" selected the preview shows kept 2718
     (green) and dropped 127 (red) on the cell. MCP's
     `editor_scatter_graph_edit` can also `select` nodes. Flying the
     preview camera is wired as in the scene's viewport but needs the
     mouse, so it was not tried by me.
   - **Tooltips** (asked for on 2026-11-21): each kind explains itself
     (`NodeKind::description`, settings named as the inspector lists
     them; a test keeps the two in step). The canvas shows it after the
     cursor rests on a node for half a second, and in the add menu beside
     the highlighted kind. Not seen by me (needs the mouse).
   - **Chance colours and a cut multiplier** (asked for on 2026-11-21):
     the trace keeps each point's density, so a selected filter that
     fades density (Slope, Height, World chance, Noise) colours what came
     in by the share it let through, in five steps from dropped (red) to
     0.75–1 (green); for World chance that share is the world's chance.
     `Density cut` has a `multiplier` (0–4, default 1): kept if the
     random number is under density × multiplier. Files from before load
     with 1 (`upgrade` in `graph/mod.rs`). Checked in the demo editor: a
     meadow cell all in chance 0.50–0.75; the multiplier at 2 took one
     cell from 467 to 897 tufts.

   - **Graphs only, world seed, biomes** (user's decisions, 2026-11-21):
     "das system sollte das einzige sein" — scatter graphs are the only
     way to scatter models (houses, power poles stay as they are). Old
     scenes with model layers need no support; the demo is converted.
     - *Layers:* `ScatterLayerData` is just `(asset: <graph>)`; model,
       density, tag, raw files and the default trees are gone; new
       terrains start bare; the picker offers graphs; inspector rows are
       `graph N`. `ScatterGraph::random_layer` keeps building the old
       layers' chain for tests.
     - *Demo trees:* `assets/scatter/Trees.scatter.ron`, two chains
       (Random points with the old layers' salts as seeds, 21 per hectare,
       World chance untagged, Density cut, Spawn mesh landscape with
       collision): the same trees as before, checked bit for bit.
     - *World seed:* Surface points, Random points and Noise get
       `world seed` (on/off); on, the seed used is the world's mixed with
       the node's own number, so nodes still differ by their numbers and a
       new world gets new patterns. Resolved when a layer loads
       (`ScatterGraph::with_world_seed`), so planting, far models and the
       editor's counts agree; a new world seed reloads the layers.
     - *Filter: Biome:* the world names its biomes
       (`TerrainSource::scatter_biomes`) and weighs them at a spot
       (`scatter_biome_weight`, far: `far_scatter_biome_weight`); the node
       picks one by name and multiplies density by its weight (soft at
       borders). One graph per biome is a graph starting with it.
     - *As built* (2026-11-21): as designed. Checked: the demo's
       Trees graph plants the very trees of the two layers it replaced
       (demo test `the_trees_graph_plants_the_trees_of_the_layers_it_
       replaced`, three columns, both kinds); the main scene opens with
       "1 graph loaded" and the same 3622 scatter cells at the start view;
       the demo's biome weights add up to 1 and agree with the dominant
       biome (`scatter_graphs_see_the_biomes_by_name`). MCP's scatter graph
       tools look a name up among scatter graphs first (the model Trees and
       the graph Trees share a name).

   - **Clearances in graphs** (user's request, 2026-11-21): no fixed
     rule in the world may keep the ground bare around power lines or
     houses; graphs decide. Design:
     - the world names features and measures distances to them
       (`TerrainSource::scatter_features`, `scatter_distance`, far:
       `far_scatter_distance`; infinite beyond its reach, 64 m in the
       demo): "houses", "power lines", "power poles" (poles and boxes),
       "wind turbines";
     - `Filter: Clearance { feature, distance, soft }` keeps points at
       least `distance` metres from the feature, density fading in over
       `soft` beyond;
     - the demo's `scatter_chance` loses the power grid's and the houses'
       clearings (town rules stay); the Trees graph gets the old
       distances (lines 4.5, poles 3, turbines 35, houses 3 m), the
       Meadow keeps grass out of houses only (0.5 m).
     - *As built* (2026-11-21): as designed; demo test
       `the_trees_graph_keeps_clear_of_power_and_houses` (no tree nearer
       than the four distances in columns with a pole, a turbine and the
       start); in the editor, grass now grows under a power line by the
       start. Found on the way: the graph editor kept an open copy of the
       Trees graph and saved it over the new file; it now follows the file
       on disk (an unchanged copy reloads, an edited one warns).
       Then (user's wish): the demo's systems announce their features
       themselves (`CLEARANCE_FEATURES` in `houses.rs` and
       `power/world.rs`), `landscape/features.rs` gathers them, the terrain
       source names none.

   - **Fade settings** (user's wish, 2026-11-21): a detail `Spawn mesh`
     has `fade` (the share of its distance, at the far end, it fades over;
     0.2 as before) and `fade mode`: `shrink` (as before) or `thin` (each
     model vanishes whole at its own point of the fade, from a number of
     its own position; vertex shader only, so all passes agree). Older
     graphs load with 0.2 and shrink. Checked in the demo editor with fade
     0.6: the two modes differ only in the fading band, not within 24 m.

7. **Demo**: grass graph (meadows: lush biomes, gentle slopes, patches by
   noise, none on roads/water/towns), then stones and bushes with the same
   system when the user has models for them.

Each step ends with tests passing and, from step 4 on, a look in the real
editor.

## Decisions (the user's, 2026-11-21)

1. Name: **Scatter Graph** (assets `*.scatter.ron`).
2. Editing: a **real node editor** with wires from the start, not a list.
3. Grass is **looks only**: walk-through, no colliders, no ids per
   instance (detail outputs cannot be removed one by one).
