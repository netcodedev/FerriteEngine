//! Scatter graphs: rules, put together as a graph of nodes, that turn a
//! piece of ground into placements of models (grass, stones, bushes,
//! trees). See docs/scatter-graphs.md.
//!
//! A graph is pure data (a `*.scatter.ron` asset): nodes with stable ids
//! and wires from an output pin to an input pin. Points flow along the
//! wires: sources make them, filters drop them or lower their density,
//! transforms turn, scale and move them, and `SpawnMesh` outputs collect
//! them as placements. `evaluate` (see `eval`) works a graph out for a
//! rectangle of ground; the same graph, seed and ground give the same
//! placements every time and on any thread.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::core::{
    assets::AssetRef,
    graphics::{Param, Resolved},
};


mod edit;
mod eval;
pub mod gpu;
#[cfg(test)]
mod tests;

pub use edit::GraphHistory;
pub use eval::*;

/// What a scatter graph file's name ends with.
pub const SCATTER_GRAPH_SUFFIX: &str = ".scatter.ron";

/// Whether `path` names a scatter graph file.
pub fn is_scatter_graph_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_lowercase().ends_with(SCATTER_GRAPH_SUFFIX))
}

/// The graph's name: its file name without `.scatter.ron`.
pub fn scatter_graph_name(path: &Path) -> String {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let cut = name.len().saturating_sub(SCATTER_GRAPH_SUFFIX.len());
    if name.to_lowercase().ends_with(SCATTER_GRAPH_SUFFIX) {
        name[..cut].to_string()
    } else {
        name.to_string()
    }
}

/// A node's id, stable for the life of the graph (wires refer to it).
/// Written as a plain number.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(transparent)]
pub struct NodeId(pub u32);

/// One pin of a node: `pin` counts the node's inputs (or outputs) from 0.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PinRef {
    pub node: NodeId,
    pub pin: u8,
}

/// Points flow from `from` (an output pin) to `to` (an input pin).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Wire {
    pub from: PinRef,
    pub to: PinRef,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GraphNode {
    pub id: NodeId,
    pub kind: NodeKind,
    /// Where the node editor shows it (editor-only).
    #[serde(default)]
    pub position: [f32; 2],
}

/// How a `Split` node divides its points.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitBy {
    /// A point's density against the threshold.
    Density,
    /// A random number of the point's own (0..1) against the threshold:
    /// that share of the points goes below.
    Random,
}

/// How far from the camera an output's models are planted, as the graph
/// says: the detail distance may follow a graphics setting (see
/// `ScatterGraph::with_settings`, which makes a `ScatterRange` of it).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum SpawnRange {
    /// See `ScatterRange::Landscape`.
    Landscape,
    /// See `ScatterRange::Detail`.
    Detail { distance: Param<f32> },
}

impl SpawnRange {
    /// As planted: a bound distance at High unless the graph was resolved
    /// (`ScatterGraph::with_settings`), when it is fixed.
    pub fn resolved(&self) -> ScatterRange {
        match self {
            SpawnRange::Landscape => ScatterRange::Landscape,
            SpawnRange::Detail { distance } => ScatterRange::Detail { distance: distance.high() },
        }
    }

    pub fn is_landscape(&self) -> bool {
        matches!(self, SpawnRange::Landscape)
    }
}

/// How far from the camera an output's models are planted.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum ScatterRange {
    /// Over every loaded chunk, with colliders, and pictured beyond them
    /// (trees, large rocks).
    Landscape,
    /// Only within `distance` metres of the camera, no colliders, no far
    /// pictures (grass, flowers, pebbles).
    Detail { distance: f32 },
}

/// An output: the model planted at the points that reach it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SpawnMesh {
    /// The model asset: all its variants, or the one named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<AssetRef>,
    /// A raw model file below `assets/models/`, when there is no asset.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    pub range: SpawnRange,
    /// Superseded by `interactive` (it never gave colliders of its own);
    /// read from older files and kept.
    #[serde(default)]
    pub collision: bool,
    /// Whether the models are part of the game: they get colliders near
    /// the camera, can be felled or taken, and a dedicated server works
    /// them out (on the CPU). Without, they are looks only: no colliders,
    /// worked out on the GPU where there is one. Unset: landscape outputs
    /// are, detail outputs are not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interactive: Option<bool>,
    #[serde(default = "yes")]
    pub shadows: Param<bool>,
    /// How much the models sway in the wind, 0..1.
    #[serde(default)]
    pub wind: Param<f32>,
    /// How much the models take on the colour of the ground they stand on
    /// (`TerrainSource::scatter_tint`), 0..1.
    #[serde(default)]
    pub tint: f32,
    /// How far the shading normal bends towards the sky, 0..1: grass lit
    /// like the ground rather than as upright cards.
    #[serde(default)]
    pub normals_up: f32,
    /// Detail range: the share of `distance`, at its far end, over which
    /// the models fade away (0..1).
    #[serde(default = "default_fade")]
    pub fade: Param<f32>,
    /// How they fade away there.
    #[serde(default)]
    pub fade_mode: FadeMode,
    /// The share of the points that arriving get a model, 0..1: fewer
    /// drops some, never moves one. For detail outputs the graphics
    /// settings lower a fixed value further (`scatter.detail_density`).
    #[serde(default = "full", skip_serializing_if = "is_full")]
    pub density: Param<f32>,
    /// Which of the model's variants are planted how often: each listed
    /// one by its weight relative to the others, the ones not listed never.
    /// Empty: all equally. Ignored when `asset` names one variant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<VariantShare>,
}

/// One biome of a `Filter: Biome` and how much of the density it keeps
/// there, 0..1.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BiomeShare {
    pub biome: String,
    pub weight: f32,
}

/// The biomes of a `Filter: Biome` with their weights: the list, or the
/// single `biome` of an older file at weight 1.
pub fn biome_shares<'a>(biome: &'a str, biomes: &'a [BiomeShare]) -> Vec<(&'a str, f32)> {
    if biomes.is_empty() {
        if biome.is_empty() {
            Vec::new()
        } else {
            vec![(biome, 1.0)]
        }
    } else {
        biomes.iter().map(|share| (share.biome.as_str(), share.weight)).collect()
    }
}

/// One variant of a `Spawn mesh`'s model and how often it is planted,
/// relative to the others listed.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct VariantShare {
    pub name: String,
    pub weight: f32,
}

impl SpawnMesh {
    /// See `interactive`.
    pub fn is_interactive(&self) -> bool {
        self.interactive.unwrap_or(self.range.is_landscape())
    }
}

/// How a detail output's models fade away towards the end of their range.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FadeMode {
    /// Each shrinks to nothing about its base.
    #[default]
    Shrink,
    /// They thin out: each vanishes whole at its own point of the fade.
    Thin,
}

impl FadeMode {
    pub const NAMES: [&'static str; 2] = ["shrink", "thin"];

    pub fn name(self) -> &'static str {
        match self {
            FadeMode::Shrink => "shrink",
            FadeMode::Thin => "thin",
        }
    }
}

fn default_fade() -> Param<f32> {
    Param::Fixed(0.2)
}

fn yes() -> Param<bool> {
    Param::Fixed(true)
}

fn full() -> Param<f32> {
    Param::Fixed(1.0)
}

fn is_full(density: &Param<f32>) -> bool {
    *density == Param::Fixed(1.0)
}

fn one() -> f32 {
    1.0
}

/// What a node does, with its settings. Angles are in degrees, lengths
/// in metres.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum NodeKind {
    /// Evenly spread points: one per `spacing` square of a grid laid over
    /// the whole world, moved within it by up to `jitter` (0..1) of the
    /// spacing.
    SurfacePoints {
        spacing: Param<f32>,
        jitter: f32,
        seed: u64,
        /// Mix the world's seed into `seed` (see `ScatterGraph::with_world_seed`).
        #[serde(default)]
        world_seed: bool,
    },
    /// Random points, `per_hectare` tried per 100 m x 100 m, on the very
    /// spots the terrain's scatter layers use (see `chunk::scatter_spots`),
    /// each with its own turn about the up axis.
    RandomPoints {
        per_hectare: Param<f32>,
        seed: u64,
        #[serde(default)]
        world_seed: bool,
    },
    /// Keeps points where the ground's slope is between `min` and `max`,
    /// fading out over `soft` beyond them.
    Slope { min: f32, max: f32, soft: f32 },
    /// Keeps points whose height is between `min` and `max`, fading out
    /// over `soft` beyond them.
    Height { min: f32, max: f32, soft: f32 },
    /// Multiplies the density by how likely the world lets something
    /// tagged `tag` grow there (`TerrainSource::scatter_chance`: water,
    /// roads, towns, biomes).
    WorldChance { tag: String },
    /// Multiplies the density by a noise mask: patches `wavelength` metres
    /// across, the share above `threshold` (0..1) kept, with an edge
    /// `softness` wide.
    Noise {
        wavelength: f32,
        threshold: f32,
        softness: f32,
        seed: u64,
        #[serde(default)]
        world_seed: bool,
    },
    /// Multiplies the density by how much the point's biomes allow: the sum,
    /// over `biomes`, of each one's weight times how much of that biome there
    /// is at the point (`TerrainSource::scatter_biome_weight`: 1 inside it,
    /// fading at its borders, 0 elsewhere), at most 1. Files from before the
    /// list name one biome in `biome` (weight 1); see `biome_shares`.
    Biome {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        biome: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        biomes: Vec<BiomeShare>,
    },
    /// Keeps points at least `distance` metres from the world's `feature`
    /// (`TerrainSource::scatter_distance`: houses, power lines, ...), their
    /// density fading in over `soft` metres beyond.
    Clearance { feature: String, distance: f32, soft: f32 },
    /// Keeps a point if its random number is under its density times
    /// `multiplier`: turns soft values into "there or not"; a multiplier
    /// above 1 keeps more than the density says, below 1 fewer.
    DensityCut {
        #[serde(default = "one")]
        multiplier: f32,
    },
    /// Drops the points (first input) within `radius` of any point of the
    /// second input.
    KeepAwayFrom { radius: f32 },
    /// Turns the points: a random yaw between `yaw_min` and `yaw_max`; up
    /// leaning with the ground by `align` (0 upright .. 1 along the
    /// slope), plus up to `tilt` at random.
    Rotate { yaw_min: f32, yaw_max: f32, align: f32, tilt: f32 },
    /// Scales the points: uniformly by `min..max` at random, upwards by a
    /// further `height_min..height_max`; `by_density` (0..1) shrinks
    /// points of low density.
    Scale { min: f32, max: f32, height_min: f32, height_max: f32, by_density: f32 },
    /// Moves the points up by `min..max` at random (below 0: into the
    /// ground).
    Offset { min: f32, max: f32 },
    /// The points of every wire into its input.
    Merge,
    /// Points at or above `threshold` to the first output, the others to
    /// the second.
    Split { by: SplitBy, threshold: f32 },
    /// An output.
    SpawnMesh(SpawnMesh),
}

/// What a node does to points, by kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeRole {
    /// Makes points.
    Source,
    /// Drops points or lowers their density.
    Filter,
    /// Turns, scales or moves points.
    Transform,
    /// Joins or divides the flow of points.
    Flow,
    /// Plants models at the points.
    Output,
}

/// An input pin of a node kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputPin {
    pub name: &'static str,
    /// Takes any number of wires (otherwise at most one).
    pub multi: bool,
}

const POINTS_IN: &[InputPin] = &[InputPin { name: "points", multi: false }];
const POINTS_OUT: &[&str] = &["points"];

impl NodeKind {
    /// Its name in lists and the node editor: its role, then what it does
    /// ("Filter: Slope").
    pub fn label(&self) -> &'static str {
        match self {
            NodeKind::SurfacePoints { .. } => "Source: Surface points",
            NodeKind::RandomPoints { .. } => "Source: Random points",
            NodeKind::Slope { .. } => "Filter: Slope",
            NodeKind::Height { .. } => "Filter: Height",
            NodeKind::WorldChance { .. } => "Filter: World chance",
            NodeKind::Noise { .. } => "Filter: Noise",
            NodeKind::Biome { .. } => "Filter: Biome",
            NodeKind::Clearance { .. } => "Filter: Clearance",
            NodeKind::DensityCut { .. } => "Filter: Density cut",
            NodeKind::KeepAwayFrom { .. } => "Filter: Keep away from",
            NodeKind::Rotate { .. } => "Transform: Rotate",
            NodeKind::Scale { .. } => "Transform: Scale",
            NodeKind::Offset { .. } => "Transform: Offset",
            NodeKind::Merge => "Flow: Merge",
            NodeKind::Split { .. } => "Flow: Split",
            NodeKind::SpawnMesh(_) => "Output: Spawn mesh",
        }
    }

    /// What the node does, in a few sentences, for tooltips. Settings are
    /// named in backticks, as the inspector lists them.
    pub fn description(&self) -> &'static str {
        match self {
            NodeKind::SurfacePoints { .. } => {
                "Lays points evenly over the ground: one per grid square of `spacing` metres, moved at random \
                 by up to `jitter` of it. The start for dense things such as grass. With `world seed` the \
                 pattern changes with the world."
            }
            NodeKind::RandomPoints { .. } => {
                "Lays random points, so many `per hectare`, on the very spots the terrain's scatter layers \
                 use. The start for sparse things such as trees. With `world seed` they change with the world."
            }
            NodeKind::Slope { .. } => {
                "Keeps points where the ground is between `min` and `max` degrees steep. Beyond, over `soft` \
                 degrees, their density fades out; a Density cut later decides which of those stay."
            }
            NodeKind::Height { .. } => {
                "Keeps points standing between `min` and `max` metres high. Beyond, over `soft` metres, their \
                 density fades out; a Density cut later decides which of those stay."
            }
            NodeKind::WorldChance { .. } => {
                "Lowers each point's density to what the world allows for this `tag` there: none on water, \
                 roads or in towns, more where the land is lush. Follow it with a Density cut."
            }
            NodeKind::Noise { .. } => {
                "Lays a noise pattern over the ground and keeps the points in its patches: `wavelength` sets \
                 their size, `threshold` how much stays bare, `softness` how gently patches end. With `world seed` they change with the world."
            }
            NodeKind::Biome { .. } => {
                "Keeps points in the world's biomes it lists, each with its own weight: multiplies their \
                 density by the weight of the biome they stand in (0 drops them, 1 keeps them all). At a \
                 border the biomes' weights blend. One node can say \"oaks: forest 1, plains 0.15\"."
            }
            NodeKind::Clearance { .. } => {
                "Keeps the ground clear around one of the world's features (houses, power lines, poles, \
                 wind turbines): keeps points at least `distance` metres from the nearest `feature`, their \
                 density fading in over `soft` metres beyond."
            }
            NodeKind::DensityCut { .. } => {
                "Turns density into yes or no: keeps each point by chance, as likely as its density times \
                 `multiplier` (above 1 more, below 1 fewer). Put it after the filters that fade density \
                 (Slope, Height, World chance, Noise)."
            }
            NodeKind::KeepAwayFrom { .. } => {
                "Drops points within `radius` metres of the points wired into its second input, \
                 e.g. no grass growing through rocks."
            }
            NodeKind::Rotate { .. } => {
                "Turns points about their up axis at random between `yaw min` and `yaw max`, leans them with \
                 the slope by `align` (0 upright, 1 along the ground) and tilts them by up to `tilt` degrees."
            }
            NodeKind::Scale { .. } => {
                "Sizes points at random between `min` and `max`, makes them taller by `height min` to \
                 `height max`, and smaller where their density is low (`by density`)."
            }
            NodeKind::Offset { .. } => {
                "Moves points up or down by a random amount between `min` and `max` metres; below 0 sinks \
                 them into the ground (rocks)."
            }
            NodeKind::Merge => "Joins the points of every wire into its input into one flow.",
            NodeKind::Split { .. } => {
                "Divides points in two: those at or above `threshold` (`by` density, or by chance) leave by \
                 the first output, the others by the second."
            }
            NodeKind::SpawnMesh(_) => {
                "Plants its `model` at every point that arrives. Landscape `range`: over all loaded ground, \
                 with colliders and far pictures (trees). Detail: only within `distance` of the camera \
                 (grass), fading away over the last `fade` of it as the `fade mode` says: shrink, or thin \
                 out. A model with several variants plants them all alike, or each as often as its variant \
                 weight says (0: never)."
            }
        }
    }

    /// What the node does to points.
    pub fn role(&self) -> NodeRole {
        match self {
            NodeKind::SurfacePoints { .. } | NodeKind::RandomPoints { .. } => NodeRole::Source,
            NodeKind::Slope { .. }
            | NodeKind::Height { .. }
            | NodeKind::WorldChance { .. }
            | NodeKind::Noise { .. }
            | NodeKind::Biome { .. }
            | NodeKind::Clearance { .. }
            | NodeKind::DensityCut { .. }
            | NodeKind::KeepAwayFrom { .. } => NodeRole::Filter,
            NodeKind::Rotate { .. } | NodeKind::Scale { .. } | NodeKind::Offset { .. } => NodeRole::Transform,
            NodeKind::Merge | NodeKind::Split { .. } => NodeRole::Flow,
            NodeKind::SpawnMesh(_) => NodeRole::Output,
        }
    }

    /// Whether `name` names this kind: its label, with or without the role
    /// ("Filter: Slope" or "Slope"), any case, spaces and underscores aside.
    pub fn is_named(&self, name: &str) -> bool {
        let plain = |s: &str| s.to_lowercase().replace([' ', '_'], "");
        let label = self.label();
        let short = label.split_once(": ").map_or(label, |(_, s)| s);
        plain(name) == plain(label) || plain(name) == plain(short)
    }

    pub fn inputs(&self) -> &'static [InputPin] {
        match self {
            NodeKind::SurfacePoints { .. } | NodeKind::RandomPoints { .. } => &[],
            NodeKind::KeepAwayFrom { .. } => &[
                InputPin { name: "points", multi: false },
                InputPin { name: "away from", multi: false },
            ],
            NodeKind::Merge => &[InputPin { name: "points", multi: true }],
            _ => POINTS_IN,
        }
    }

    pub fn outputs(&self) -> &'static [&'static str] {
        match self {
            NodeKind::SpawnMesh(_) => &[],
            NodeKind::Split { .. } => &["above", "below"],
            _ => POINTS_OUT,
        }
    }
}

/// Something wrong with a graph's structure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphProblem {
    DuplicateNode(NodeId),
    /// A wire from or to a node that is not there, or a pin it does not
    /// have.
    BadWire(Wire),
    /// More than one wire into an input that takes one.
    InputWiredTwice(PinRef),
    /// Points would flow in a circle through these nodes.
    Cycle(Vec<NodeId>),
}

impl std::fmt::Display for GraphProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GraphProblem::DuplicateNode(id) => write!(f, "two nodes have the id {}", id.0),
            GraphProblem::BadWire(w) => write!(
                f,
                "a wire from node {} pin {} to node {} pin {} leads nowhere",
                w.from.node.0, w.from.pin, w.to.node.0, w.to.pin
            ),
            GraphProblem::InputWiredTwice(p) => {
                write!(f, "input {} of node {} has more than one wire", p.pin, p.node.0)
            }
            GraphProblem::Cycle(ids) => {
                let ids: Vec<String> = ids.iter().map(|id| id.0.to_string()).collect();
                write!(f, "points flow in a circle through nodes {}", ids.join(", "))
            }
        }
    }
}

/// A scatter graph, as stored in a `*.scatter.ron` file.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ScatterGraph {
    #[serde(default)]
    pub nodes: Vec<GraphNode>,
    #[serde(default)]
    pub wires: Vec<Wire>,
}

impl ScatterGraph {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_ron(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn from_ron(text: &str) -> Result<Self, String> {
        ron::from_str(&upgrade(text)).map_err(|e| e.to_string())
    }

    pub fn to_ron(&self) -> String {
        let config = ron::ser::PrettyConfig::new().struct_names(false);
        ron::ser::to_string_pretty(self, config).expect("a scatter graph always serialises")
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        fs::write(path, self.to_ron()).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn node(&self, id: NodeId) -> Option<&GraphNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// An id no node has yet.
    pub fn next_id(&self) -> NodeId {
        NodeId(self.nodes.iter().map(|n| n.id.0 + 1).max().unwrap_or(0))
    }

    /// Add a node; returns its id.
    pub fn add(&mut self, kind: NodeKind) -> NodeId {
        let id = self.next_id();
        self.nodes.push(GraphNode { id, kind, position: [0.0, 0.0] });
        id
    }

    /// Wire output `from_pin` of `from` to input `to_pin` of `to`.
    pub fn connect(&mut self, from: NodeId, from_pin: u8, to: NodeId, to_pin: u8) {
        self.wires.push(Wire {
            from: PinRef { node: from, pin: from_pin },
            to: PinRef { node: to, pin: to_pin },
        });
    }

    /// A chain: each node's first output into the next one's first input.
    pub fn chain(kinds: impl IntoIterator<Item = NodeKind>) -> Self {
        let mut graph = Self::default();
        let mut last: Option<NodeId> = None;
        for (index, kind) in kinds.into_iter().enumerate() {
            let id = graph.add(kind);
            if let Some(node) = graph.nodes.iter_mut().find(|n| n.id == id) {
                node.position = [index as f32 * 220.0, 0.0];
            }
            if let Some(last) = last {
                graph.connect(last, 0, id, 0);
            }
            last = Some(id);
        }
        graph
    }

    /// The chain the scatter layers of old (a model and a density) were:
    /// `model` on random spots, `per_hectare` of them, as many as the world
    /// lets grow for `tag` (`seed`: the old layer's salt).
    pub fn random_layer(model: Option<AssetRef>, per_hectare: f32, tag: &str, seed: u64) -> Self {
        Self::chain([
            NodeKind::RandomPoints { per_hectare: Param::Fixed(per_hectare.max(0.0)), seed, world_seed: false },
            NodeKind::WorldChance { tag: tag.to_string() },
            NodeKind::DensityCut { multiplier: 1.0 },
            NodeKind::SpawnMesh(SpawnMesh {
                asset: model,
                model: String::new(),
                range: SpawnRange::Landscape,
                collision: true,
                interactive: None,
                shadows: yes(),
                wind: Param::Fixed(0.0),
                tint: 0.0,
                normals_up: 0.0,
                fade: default_fade(),
                fade_mode: FadeMode::Shrink,
                density: full(),
                variants: Vec::new(),
            }),
        ])
    }

    /// The graph as the world `world` plants it: the seeds of nodes that
    /// take the world's seed mixed with it (and no longer marked so).
    pub fn with_world_seed(&self, world: u64) -> ScatterGraph {
        let mut graph = self.clone();
        let mix = |seed: u64| {
            let mut z = world ^ seed.wrapping_mul(0x9E3779B97F4A7C15);
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
            z ^ (z >> 31)
        };
        for node in &mut graph.nodes {
            match &mut node.kind {
                NodeKind::SurfacePoints { seed, world_seed, .. }
                | NodeKind::RandomPoints { seed, world_seed, .. }
                | NodeKind::Noise { seed, world_seed, .. }
                    if *world_seed =>
                {
                    *seed = mix(*seed);
                    *world_seed = false;
                }
                _ => {}
            }
        }
        graph
    }

    /// The graph as planted with the graphics settings `settings`: every
    /// value bound to a setting fixed at its level, fixed detail
    /// distances and densities scaled by the vegetation knobs.
    ///
    /// Graphics settings change the look, not the world: whatever leads
    /// to a landscape output (colliders, trees to fell, the world cache)
    /// is fixed at High and not scaled, whatever the settings say.
    pub fn with_settings(&self, settings: &Resolved) -> ScatterGraph {
        let landscape = self.feeding_landscape();
        let knobs = &settings.engine;
        let mut graph = self.clone();
        for node in &mut graph.nodes {
            let detail = !landscape.contains(&node.id);
            let fixed = |param: &Param<f32>| match detail {
                false => Param::Fixed(param.high()),
                true => Param::Fixed(param.resolve(settings)),
            };
            match &mut node.kind {
                NodeKind::SurfacePoints { spacing, .. } => *spacing = fixed(spacing),
                NodeKind::RandomPoints { per_hectare, .. } => *per_hectare = fixed(per_hectare),
                NodeKind::SpawnMesh(spawn) => {
                    spawn.shadows = Param::Fixed(if detail { spawn.shadows.resolve(settings) } else { spawn.shadows.high() });
                    spawn.wind = fixed(&spawn.wind);
                    spawn.fade = fixed(&spawn.fade);
                    // A fixed distance or density of a detail output
                    // follows the vegetation level by the knobs; a bound
                    // one is what its author gave for the level.
                    let scale = |param: &Param<f32>, by: f32| match (detail, param) {
                        (true, Param::Fixed(value)) => Param::Fixed(value * by),
                        _ => fixed(param),
                    };
                    spawn.density = scale(&spawn.density, knobs.detail_density);
                    if let SpawnRange::Detail { distance } = &mut spawn.range {
                        *distance = scale(distance, knobs.detail_distance_factor);
                    }
                }
                _ => {}
            }
        }
        graph
    }

    /// The nodes whose points reach a landscape output (and those
    /// outputs): fixed at High by `with_settings`.
    pub fn feeding_landscape(&self) -> HashSet<NodeId> {
        let mut found = HashSet::new();
        let mut stack: Vec<NodeId> = self
            .outputs()
            .filter(|(_, spawn)| spawn.range.is_landscape())
            .map(|(id, _)| id)
            .collect();
        while let Some(id) = stack.pop() {
            if found.insert(id) {
                stack.extend(self.wires.iter().filter(|w| w.to.node == id).map(|w| w.from.node));
            }
        }
        found
    }

    /// The graphics settings its values are bound to (sorted, once each).
    pub fn settings_used(&self) -> Vec<String> {
        let mut used: Vec<String> = Vec::new();
        let mut add = |setting: Option<&str>| {
            if let Some(setting) = setting {
                if !used.iter().any(|u| u == setting) {
                    used.push(setting.to_string());
                }
            }
        };
        for node in &self.nodes {
            match &node.kind {
                NodeKind::SurfacePoints { spacing, .. } => add(spacing.setting()),
                NodeKind::RandomPoints { per_hectare, .. } => add(per_hectare.setting()),
                NodeKind::SpawnMesh(spawn) => {
                    add(spawn.shadows.setting());
                    add(spawn.wind.setting());
                    add(spawn.fade.setting());
                    add(spawn.density.setting());
                    if let SpawnRange::Detail { distance } = &spawn.range {
                        add(distance.setting());
                    }
                }
                _ => {}
            }
        }
        used.sort();
        used
    }

    /// Nodes with a value bound to a graphics setting that leads to a
    /// landscape output: `with_settings` ignores the binding there (the
    /// node editor warns).
    pub fn bindings_ignored(&self) -> Vec<NodeId> {
        let landscape = self.feeding_landscape();
        self.nodes
            .iter()
            .filter(|node| landscape.contains(&node.id))
            .filter(|node| match &node.kind {
                NodeKind::SurfacePoints { spacing, .. } => spacing.is_bound(),
                NodeKind::RandomPoints { per_hectare, .. } => per_hectare.is_bound(),
                NodeKind::SpawnMesh(spawn) => {
                    spawn.shadows.is_bound()
                        || spawn.wind.is_bound()
                        || spawn.fade.is_bound()
                        || spawn.density.is_bound()
                        || matches!(&spawn.range, SpawnRange::Detail { distance } if distance.is_bound())
                }
                _ => false,
            })
            .map(|node| node.id)
            .collect()
    }

    /// The outputs, in node order.
    pub fn outputs(&self) -> impl Iterator<Item = (NodeId, &SpawnMesh)> {
        self.nodes.iter().filter_map(|n| match &n.kind {
            NodeKind::SpawnMesh(spawn) => Some((n.id, spawn)),
            _ => None,
        })
    }

    /// The wires into input `pin` of `node`.
    pub fn wires_into(&self, node: NodeId, pin: u8) -> impl Iterator<Item = &Wire> {
        self.wires.iter().filter(move |w| w.to.node == node && w.to.pin == pin)
    }

    /// Everything wrong with the graph's structure; empty if it can be
    /// evaluated.
    pub fn problems(&self) -> Vec<GraphProblem> {
        let mut problems = Vec::new();
        let mut kinds: HashMap<NodeId, &NodeKind> = HashMap::new();
        for node in &self.nodes {
            if kinds.insert(node.id, &node.kind).is_some() {
                problems.push(GraphProblem::DuplicateNode(node.id));
            }
        }
        let mut wired: HashSet<PinRef> = HashSet::new();
        for wire in &self.wires {
            let from_ok = kinds
                .get(&wire.from.node)
                .is_some_and(|k| (wire.from.pin as usize) < k.outputs().len());
            let to_pin = kinds
                .get(&wire.to.node)
                .and_then(|k| k.inputs().get(wire.to.pin as usize));
            match (from_ok, to_pin) {
                (true, Some(pin)) => {
                    if !wired.insert(wire.to) && !pin.multi {
                        problems.push(GraphProblem::InputWiredTwice(wire.to));
                    }
                }
                _ => problems.push(GraphProblem::BadWire(*wire)),
            }
        }
        if let Some(cycle) = self.find_cycle() {
            problems.push(GraphProblem::Cycle(cycle));
        }
        problems.dedup();
        problems
    }

    /// Nodes that feed themselves, if any.
    fn find_cycle(&self) -> Option<Vec<NodeId>> {
        // Depth-first along the wires, upstream: 1 = on the path, 2 = done.
        fn visit(
            graph: &ScatterGraph,
            node: NodeId,
            state: &mut HashMap<NodeId, u8>,
            path: &mut Vec<NodeId>,
        ) -> Option<Vec<NodeId>> {
            match state.get(&node) {
                Some(2) => return None,
                Some(1) => {
                    let start = path.iter().position(|&n| n == node).unwrap_or(0);
                    return Some(path[start..].to_vec());
                }
                _ => {}
            }
            state.insert(node, 1);
            path.push(node);
            for wire in graph.wires.iter().filter(|w| w.to.node == node) {
                if let Some(cycle) = visit(graph, wire.from.node, state, path) {
                    return Some(cycle);
                }
            }
            path.pop();
            state.insert(node, 2);
            None
        }
        let mut state = HashMap::new();
        for node in &self.nodes {
            if let Some(cycle) = visit(self, node.id, &mut state, &mut Vec::new()) {
                return Some(cycle);
            }
        }
        None
    }
}

/// A graph file brought up to date: `DensityCut` was a unit variant before
/// it had a multiplier (2026-11-21); a bare one gets the multiplier 1.
fn upgrade(text: &str) -> std::borrow::Cow<'_, str> {
    const NAME: &str = "DensityCut";
    if !text.contains(NAME) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 32);
    let mut rest = text;
    while let Some(at) = rest.find(NAME) {
        let after = &rest[at + NAME.len()..];
        let word_before = rest[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
        let word_after = after.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_');
        out.push_str(&rest[..at + NAME.len()]);
        if !word_before && !word_after && !after.trim_start().starts_with('(') {
            out.push_str("(multiplier: 1.0)");
        }
        rest = after;
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

static KNOWN_BIOMES: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Tell the node editor the biomes of the world loaded (for `Filter:
/// Biome`'s choices); the terrain does when its world changes.
pub fn set_known_biomes(biomes: Vec<String>) {
    if let Ok(mut known) = KNOWN_BIOMES.write() {
        *known = biomes;
    }
}

/// The biomes of the world loaded (see `set_known_biomes`).
pub fn known_biomes() -> Vec<String> {
    KNOWN_BIOMES.read().map(|k| k.clone()).unwrap_or_default()
}

static KNOWN_FEATURES: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Tell the node editor the features of the world loaded (for `Filter:
/// Clearance`'s choices); the terrain does when its world changes.
pub fn set_known_features(features: Vec<String>) {
    if let Ok(mut known) = KNOWN_FEATURES.write() {
        *known = features;
    }
}

/// The features of the world loaded (see `set_known_features`).
pub fn known_features() -> Vec<String> {
    KNOWN_FEATURES.read().map(|k| k.clone()).unwrap_or_default()
}
