//! Editing a scatter graph: what the node editor and the MCP tools do to
//! one. Every operation leaves a graph `problems` finds nothing wrong with
//! (if it had none): wires only between pins that exist, one wire into an
//! input that takes one, no circles. `GraphHistory` undoes and redoes.

use std::collections::{HashMap, HashSet};

use crate::core::{
    entity::component::{Property, PropertyValue},
    graphics::{level_settings, Level, Param, FIXED},
};

use super::{known_biomes, known_features, BiomeShare, FadeMode, GraphNode, NodeId, NodeKind, PinRef, ScatterGraph, SpawnMesh, SpawnRange, SplitBy, VariantShare, Wire};

/// The properties of a value that may follow a graphics setting: which
/// one it follows (`<name> follows`), then the value, or one per level
/// (`<name> low`, ...).
fn param_properties<T: Copy>(name: &str, param: &Param<T>, value: impl Fn(String, T) -> Property) -> Vec<Property> {
    let mut options = vec![FIXED.to_string()];
    options.extend(level_settings());
    let follows = param.setting().unwrap_or(FIXED).to_string();
    if !options.contains(&follows) {
        options.push(follows.clone());
    }
    let mut properties = vec![Property::choice(format!("{name} follows"), follows, options)];
    match param {
        Param::Fixed(v) => properties.push(value(name.to_string(), *v)),
        Param::ByLevel { values, .. } => {
            for level in Level::ALL {
                properties.push(value(format!("{name} {}", level.name()), *values.get(level)));
            }
        }
    }
    properties
}

fn float_param(name: &str, param: &Param<f32>, min: f32, max: f32) -> Vec<Property> {
    param_properties(name, param, |n, v| Property::ranged(n, v, min, max))
}

/// Set `param`'s property `property` (see `param_properties`) if it is one
/// of `name`'s; `None` if it is not.
fn set_param<T: Copy>(
    name: &str,
    param: &mut Param<T>,
    property: &str,
    value: &PropertyValue,
    read: impl Fn(&PropertyValue) -> Option<T>,
) -> Option<bool> {
    let rest = property.strip_prefix(name)?;
    if rest == " follows" {
        let Some(setting) = value.as_text() else { return Some(false) };
        let setting = setting.trim();
        if setting.is_empty() {
            return Some(false);
        }
        if setting == FIXED {
            *param = Param::Fixed(param.high());
        } else if let Param::ByLevel { setting: bound, .. } = param {
            // Bound anew: every level keeps its value.
            *bound = setting.to_string();
        } else {
            // Every level starts at the value it had.
            *param = Param::bound(setting, param.high());
        }
        return Some(true);
    }
    // `<name>` or `<name> <level>`; anything else is another property
    // ("fade mode" is not one of "fade"'s).
    let level = match rest {
        "" => None,
        rest => Some(rest.strip_prefix(' ').and_then(Level::from_name)?),
    };
    let Some(v) = read(value) else { return Some(false) };
    match (level, param) {
        // A plain value: fixed from now on.
        (None, param) => *param = Param::Fixed(v),
        (Some(level), Param::ByLevel { values, .. }) => *values.get_mut(level) = v,
        (Some(_), Param::Fixed(_)) => return Some(false),
    }
    Some(true)
}

fn set_float_param(name: &str, param: &mut Param<f32>, property: &str, value: &PropertyValue, min: f32) -> Option<bool> {
    set_param(name, param, property, value, |v| v.as_f32().map(|v| v.max(min)))
}

impl ScatterGraph {
    /// Add a node at `position` (node editor units); returns its id.
    pub fn add_node(&mut self, kind: NodeKind, position: [f32; 2]) -> NodeId {
        let id = self.next_id();
        self.nodes.push(GraphNode { id, kind, position });
        id
    }

    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut GraphNode> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    /// Remove nodes and every wire from or to them.
    pub fn remove_nodes(&mut self, ids: &[NodeId]) {
        self.nodes.retain(|n| !ids.contains(&n.id));
        self.wires.retain(|w| !ids.contains(&w.from.node) && !ids.contains(&w.to.node));
    }

    /// Move nodes by `delta`.
    pub fn move_nodes(&mut self, ids: &[NodeId], delta: [f32; 2]) {
        for node in self.nodes.iter_mut().filter(|n| ids.contains(&n.id)) {
            node.position = [node.position[0] + delta[0], node.position[1] + delta[1]];
        }
    }

    /// Whether output `from` may be wired to input `to`, and why not.
    pub fn can_wire(&self, from: PinRef, to: PinRef) -> Result<(), String> {
        let source = self.node(from.node).ok_or("no such node")?;
        let target = self.node(to.node).ok_or("no such node")?;
        if from.pin as usize >= source.kind.outputs().len() {
            return Err(format!("{} has no output {}", source.kind.label(), from.pin));
        }
        if to.pin as usize >= target.kind.inputs().len() {
            return Err(format!("{} has no input {}", target.kind.label(), to.pin));
        }
        if from.node == to.node || self.feeds(to.node, from.node) {
            return Err("points would flow in a circle".into());
        }
        Ok(())
    }

    /// Whether points of `upstream` reach `downstream` along the wires.
    pub fn feeds(&self, upstream: NodeId, downstream: NodeId) -> bool {
        let mut seen = HashSet::new();
        let mut open = vec![upstream];
        while let Some(node) = open.pop() {
            if node == downstream {
                return true;
            }
            if seen.insert(node) {
                open.extend(self.wires.iter().filter(|w| w.from.node == node).map(|w| w.to.node));
            }
        }
        false
    }

    /// Wire output `from` to input `to`. A wire already in an input that
    /// takes one is replaced; the same wire twice is one.
    pub fn wire(&mut self, from: PinRef, to: PinRef) -> Result<(), String> {
        self.can_wire(from, to)?;
        let multi = self
            .node(to.node)
            .and_then(|n| n.kind.inputs().get(to.pin as usize))
            .is_some_and(|pin| pin.multi);
        if multi {
            self.wires.retain(|w| !(w.from == from && w.to == to));
        } else {
            self.wires.retain(|w| w.to != to);
        }
        self.wires.push(Wire { from, to });
        Ok(())
    }

    /// Take a wire out.
    pub fn unwire(&mut self, wire: Wire) {
        self.wires.retain(|w| *w != wire);
    }

    /// The nodes `ids` and the wires between them, for the clipboard.
    pub fn copy_nodes(&self, ids: &[NodeId]) -> ScatterGraph {
        ScatterGraph {
            nodes: self.nodes.iter().filter(|n| ids.contains(&n.id)).cloned().collect(),
            wires: self
                .wires
                .iter()
                .filter(|w| ids.contains(&w.from.node) && ids.contains(&w.to.node))
                .copied()
                .collect(),
        }
    }

    /// Add the nodes and wires of `part` with new ids, moved by `offset`;
    /// returns the new ids.
    pub fn paste(&mut self, part: &ScatterGraph, offset: [f32; 2]) -> Vec<NodeId> {
        let mut new_ids: HashMap<NodeId, NodeId> = HashMap::new();
        for node in &part.nodes {
            let position = [node.position[0] + offset[0], node.position[1] + offset[1]];
            let id = self.add_node(node.kind.clone(), position);
            new_ids.insert(node.id, id);
        }
        for wire in &part.wires {
            if let (Some(&from), Some(&to)) = (new_ids.get(&wire.from.node), new_ids.get(&wire.to.node)) {
                self.wires.push(Wire {
                    from: PinRef { node: from, pin: wire.from.pin },
                    to: PinRef { node: to, pin: wire.to.pin },
                });
            }
        }
        part.nodes.iter().filter_map(|n| new_ids.get(&n.id).copied()).collect()
    }
}

impl NodeKind {
    /// One of each kind with its settings to start from, in the order the
    /// node editor's "add" menu lists them.
    pub fn catalog() -> Vec<NodeKind> {
        vec![
            NodeKind::SurfacePoints { spacing: Param::Fixed(1.0), jitter: 1.0, seed: 1, world_seed: false },
            NodeKind::RandomPoints { per_hectare: Param::Fixed(20.0), seed: 1, world_seed: false },
            NodeKind::Slope { min: 0.0, max: 30.0, soft: 5.0 },
            NodeKind::Height { min: 0.0, max: 500.0, soft: 5.0 },
            NodeKind::WorldChance { tag: String::new() },
            NodeKind::Biome {
                biome: String::new(),
                biomes: known_biomes().first().map(|b| vec![BiomeShare { biome: b.clone(), weight: 1.0 }]).unwrap_or_default(),
            },
            NodeKind::Clearance { feature: known_features().first().cloned().unwrap_or_default(), distance: 3.0, soft: 0.0 },
            NodeKind::Noise { wavelength: 25.0, threshold: 0.5, softness: 0.2, seed: 1, world_seed: false },
            NodeKind::DensityCut { multiplier: 1.0 },
            NodeKind::KeepAwayFrom { radius: 2.0 },
            NodeKind::Rotate { yaw_min: 0.0, yaw_max: 360.0, align: 0.0, tilt: 0.0 },
            NodeKind::Scale { min: 1.0, max: 1.0, height_min: 1.0, height_max: 1.0, by_density: 0.0 },
            NodeKind::Offset { min: 0.0, max: 0.0 },
            NodeKind::Merge,
            NodeKind::Split { by: SplitBy::Random, threshold: 0.5 },
            NodeKind::SpawnMesh(SpawnMesh {
                asset: None,
                model: String::new(),
                range: SpawnRange::Landscape,
                collision: false,
                interactive: None,
                shadows: Param::Fixed(true),
                wind: Param::Fixed(0.0),
                tint: 0.0,
                normals_up: 0.0,
                fade: Param::Fixed(0.2),
                fade_mode: FadeMode::Shrink,
                density: Param::Fixed(1.0),
                variants: Vec::new(),
            }),
        ]
    }

    /// The node's settings, for the inspector. A `Spawn mesh`'s model is
    /// shown, not typed: it is picked from the assets.
    pub fn properties(&self) -> Vec<Property> {
        let seed = |seed: &u64| Property::int("seed", *seed as i64);
        match self {
            NodeKind::SurfacePoints { spacing, jitter, seed: s, world_seed } => {
                let mut properties = float_param("spacing", spacing, 0.05, 50.0);
                properties.extend([
                    Property::ranged("jitter", *jitter, 0.0, 1.0),
                    seed(s),
                    Property::bool("world seed", *world_seed),
                ]);
                properties
            }
            NodeKind::RandomPoints { per_hectare, seed: s, world_seed } => {
                let mut properties = float_param("per hectare", per_hectare, 0.0, 5000.0);
                properties.extend([seed(s), Property::bool("world seed", *world_seed)]);
                properties
            }
            NodeKind::Clearance { feature, distance, soft } => {
                let features = known_features();
                let feature = if features.is_empty() {
                    Property::text("feature", feature.clone())
                } else {
                    let mut options = features;
                    if !options.contains(feature) && !feature.is_empty() {
                        options.push(feature.clone());
                    }
                    Property::choice("feature", feature.clone(), options)
                };
                vec![feature, Property::ranged("distance", *distance, 0.0, 100.0), Property::ranged("soft", *soft, 0.0, 50.0)]
            }
            NodeKind::Biome { biome, biomes } => {
                // A weight per biome of the world (0: not listed), then
                // any listed the world does not have.
                let shares = super::biome_shares(biome, biomes);
                let weight = |name: &str| shares.iter().find(|(b, _)| *b == name).map_or(0.0, |(_, w)| *w);
                let mut names = known_biomes();
                for (b, _) in &shares {
                    if !names.iter().any(|n| n == b) {
                        names.push(b.to_string());
                    }
                }
                // Setting `biome <name>` for one not shown adds it too.
                names.iter().map(|name| Property::ranged(format!("{BIOME_PREFIX}{name}"), weight(name), 0.0, 1.0)).collect()
            }
            NodeKind::Slope { min, max, soft } => vec![
                Property::ranged("min", *min, 0.0, 90.0),
                Property::ranged("max", *max, 0.0, 90.0),
                Property::ranged("soft", *soft, 0.0, 45.0),
            ],
            NodeKind::Height { min, max, soft } => vec![
                Property::float("min", *min),
                Property::float("max", *max),
                Property::ranged("soft", *soft, 0.0, 100.0),
            ],
            NodeKind::WorldChance { tag } => vec![Property::text("tag", tag.clone())],
            NodeKind::Noise { wavelength, threshold, softness, seed: s, world_seed } => vec![
                Property::ranged("wavelength", *wavelength, 0.5, 1000.0),
                Property::ranged("threshold", *threshold, 0.0, 1.0),
                Property::ranged("softness", *softness, 0.0, 1.0),
                seed(s),
                Property::bool("world seed", *world_seed),
            ],
            NodeKind::DensityCut { multiplier } => vec![Property::ranged("multiplier", *multiplier, 0.0, 4.0)],
            NodeKind::Merge => Vec::new(),
            NodeKind::KeepAwayFrom { radius } => vec![Property::ranged("radius", *radius, 0.0, 50.0)],
            NodeKind::Rotate { yaw_min, yaw_max, align, tilt } => vec![
                Property::ranged("yaw min", *yaw_min, 0.0, 360.0),
                Property::ranged("yaw max", *yaw_max, 0.0, 360.0),
                Property::ranged("align", *align, 0.0, 1.0),
                Property::ranged("tilt", *tilt, 0.0, 90.0),
            ],
            NodeKind::Scale { min, max, height_min, height_max, by_density } => vec![
                Property::ranged("min", *min, 0.01, 10.0),
                Property::ranged("max", *max, 0.01, 10.0),
                Property::ranged("height min", *height_min, 0.1, 5.0),
                Property::ranged("height max", *height_max, 0.1, 5.0),
                Property::ranged("by density", *by_density, 0.0, 1.0),
            ],
            NodeKind::Offset { min, max } => vec![Property::ranged("min", *min, -10.0, 10.0), Property::ranged("max", *max, -10.0, 10.0)],
            NodeKind::Split { by, threshold } => vec![
                Property::choice(
                    "by",
                    match by {
                        SplitBy::Density => "density",
                        SplitBy::Random => "random",
                    }
                    .to_string(),
                    vec!["density".into(), "random".into()],
                ),
                Property::ranged("threshold", *threshold, 0.0, 1.0),
            ],
            NodeKind::SpawnMesh(spawn) => {
                let model = match (&spawn.asset, spawn.model.trim()) {
                    (Some(asset), _) => crate::core::assets::database()
                        .display_name(asset)
                        .unwrap_or_else(|| format!("missing asset {}", asset.id)),
                    (None, "") => "(none)".to_string(),
                    (None, file) => file.to_string(),
                };
                let (range, distance) = match &spawn.range {
                    SpawnRange::Landscape => ("landscape", None),
                    SpawnRange::Detail { distance } => ("detail", Some(distance)),
                };
                let mut properties = vec![
                    Property::text("model", model).read_only(),
                    Property::choice("range", range.to_string(), vec!["landscape".into(), "detail".into()]),
                ];
                if let Some(distance) = distance {
                    properties.extend(float_param("distance", distance, 5.0, 300.0));
                    properties.extend(float_param("fade", &spawn.fade, 0.0, 1.0));
                    properties.push(Property::choice(
                        "fade mode",
                        spawn.fade_mode.name().to_string(),
                        FadeMode::NAMES.iter().map(|n| n.to_string()).collect(),
                    ));
                    properties.extend(float_param("density", &spawn.density, 0.0, 1.0));
                }
                properties.push(Property::bool("interactive", spawn.is_interactive()));
                properties.extend(param_properties("shadows", &spawn.shadows, |n, v| Property::bool(n, v)));
                properties.extend(float_param("wind", &spawn.wind, 0.0, 1.0));
                properties.extend([
                    Property::ranged("tint", spawn.tint, 0.0, 1.0),
                    Property::ranged("normals up", spawn.normals_up, 0.0, 1.0),
                ]);
                // How often each variant is planted (all at 1: alike).
                let names = spawn.variant_names();
                if names.len() > 1 {
                    let weight = |name: &str| {
                        if spawn.variants.is_empty() {
                            1.0
                        } else {
                            spawn.variants.iter().find(|v| v.name == name).map_or(0.0, |v| v.weight)
                        }
                    };
                    properties.extend(names.iter().map(|name| Property::ranged(format!("{VARIANT_PREFIX}{name}"), weight(name), 0.0, 1.0)));
                }
                properties
            }
        }
    }

    /// Set one of `properties`; returns whether `name` was one of them
    /// (and the value of a fitting kind).
    pub fn set_property(&mut self, name: &str, value: &PropertyValue) -> bool {
        let float = value.as_f32();
        let set = |field: &mut f32| match float {
            Some(v) => {
                *field = v;
                true
            }
            None => false,
        };
        let set_seed = |field: &mut u64| match value {
            PropertyValue::Int(v) => {
                *field = (*v).max(0) as u64;
                true
            }
            _ => false,
        };
        match (self, name) {
            (NodeKind::SurfacePoints { spacing, .. }, name) if name.starts_with("spacing") => {
                set_float_param("spacing", spacing, name, value, 0.05).unwrap_or(false)
            }
            (NodeKind::SurfacePoints { jitter, .. }, "jitter") => set(jitter),
            (NodeKind::SurfacePoints { seed, .. }, "seed") => set_seed(seed),
            (NodeKind::RandomPoints { per_hectare, .. }, name) if name.starts_with("per hectare") => {
                set_float_param("per hectare", per_hectare, name, value, 0.0).unwrap_or(false)
            }
            (NodeKind::RandomPoints { seed, .. }, "seed") => set_seed(seed),
            (NodeKind::Slope { min, .. } | NodeKind::Height { min, .. }, "min") => set(min),
            (NodeKind::Slope { max, .. } | NodeKind::Height { max, .. }, "max") => set(max),
            (NodeKind::Slope { soft, .. } | NodeKind::Height { soft, .. }, "soft") => set(soft),
            (NodeKind::WorldChance { tag }, "tag") => match value.as_text() {
                Some(text) => {
                    *tag = text.trim().to_string();
                    true
                }
                None => false,
            },
            (NodeKind::Noise { wavelength, .. }, "wavelength") => set(wavelength),
            (NodeKind::Noise { threshold, .. }, "threshold") => set(threshold),
            (NodeKind::Noise { softness, .. }, "softness") => set(softness),
            (NodeKind::Noise { seed, .. }, "seed") => set_seed(seed),
            (NodeKind::KeepAwayFrom { radius }, "radius") => set(radius),
            (
                NodeKind::SurfacePoints { world_seed, .. }
                | NodeKind::RandomPoints { world_seed, .. }
                | NodeKind::Noise { world_seed, .. },
                "world seed",
            ) => match value {
                PropertyValue::Bool(v) => {
                    *world_seed = *v;
                    true
                }
                _ => false,
            },
            (NodeKind::Clearance { feature, .. }, "feature") => match value.as_text() {
                Some(text) => {
                    *feature = text.trim().to_string();
                    true
                }
                None => false,
            },
            (NodeKind::Clearance { distance, .. }, "distance") => set(distance),
            (NodeKind::Clearance { soft, .. }, "soft") => set(soft),
            // Older name of the setting: one biome, all of it.
            (NodeKind::Biome { biome, biomes }, "biome") => match value.as_text().map(str::trim) {
                Some(text) if !text.is_empty() => {
                    biome.clear();
                    *biomes = vec![BiomeShare { biome: text.to_string(), weight: 1.0 }];
                    true
                }
                _ => false,
            },
            (NodeKind::Biome { biome, biomes }, name) if name.starts_with(BIOME_PREFIX) => {
                let Some(weight) = float else { return false };
                let name = &name[BIOME_PREFIX.len()..];
                take_old_biome(biome, biomes);
                let weight = weight.clamp(0.0, 1.0);
                match biomes.iter().position(|b| b.biome == name) {
                    Some(i) if weight <= 0.0 => {
                        biomes.remove(i);
                    }
                    Some(i) => biomes[i].weight = weight,
                    None if weight > 0.0 => biomes.push(BiomeShare { biome: name.to_string(), weight }),
                    None => {}
                }
                true
            }
            (NodeKind::DensityCut { multiplier }, "multiplier") => set(multiplier),
            (NodeKind::Rotate { yaw_min, .. }, "yaw min") => set(yaw_min),
            (NodeKind::Rotate { yaw_max, .. }, "yaw max") => set(yaw_max),
            (NodeKind::Rotate { align, .. }, "align") => set(align),
            (NodeKind::Rotate { tilt, .. }, "tilt") => set(tilt),
            (NodeKind::Scale { min, .. } | NodeKind::Offset { min, .. }, "min") => set(min),
            (NodeKind::Scale { max, .. } | NodeKind::Offset { max, .. }, "max") => set(max),
            (NodeKind::Scale { height_min, .. }, "height min") => set(height_min),
            (NodeKind::Scale { height_max, .. }, "height max") => set(height_max),
            (NodeKind::Scale { by_density, .. }, "by density") => set(by_density),
            (NodeKind::Split { by, .. }, "by") => match value.as_text() {
                Some("density") => {
                    *by = SplitBy::Density;
                    true
                }
                Some("random") => {
                    *by = SplitBy::Random;
                    true
                }
                _ => false,
            },
            (NodeKind::Split { threshold, .. }, "threshold") => set(threshold),
            (NodeKind::SpawnMesh(spawn), name) => match (name, value) {
                ("range", PropertyValue::Text(text)) => {
                    spawn.range = match (text.as_str(), &spawn.range) {
                        ("landscape", _) => SpawnRange::Landscape,
                        ("detail", SpawnRange::Detail { distance }) => SpawnRange::Detail { distance: distance.clone() },
                        ("detail", SpawnRange::Landscape) => SpawnRange::Detail { distance: Param::Fixed(60.0) },
                        _ => return false,
                    };
                    true
                }
                (name, _) if name.starts_with("distance") => match &mut spawn.range {
                    SpawnRange::Detail { distance } => set_float_param("distance", distance, name, value, 1.0).unwrap_or(false),
                    SpawnRange::Landscape => false,
                },
                ("interactive", PropertyValue::Bool(v)) => {
                    spawn.interactive = Some(*v);
                    true
                }
                (name, _) if name.starts_with(VARIANT_PREFIX) => {
                    let Some(weight) = float else { return false };
                    let name = &name[VARIANT_PREFIX.len()..];
                    let names = spawn.variant_names();
                    if !names.iter().any(|n| n == name) {
                        return false;
                    }
                    if spawn.variants.is_empty() {
                        // Until now all alike: every one at 1.
                        spawn.variants = names.iter().map(|n| VariantShare { name: n.clone(), weight: 1.0 }).collect();
                    }
                    let weight = weight.clamp(0.0, 1.0);
                    match spawn.variants.iter_mut().find(|v| v.name == name) {
                        Some(v) => v.weight = weight,
                        None => spawn.variants.push(VariantShare { name: name.to_string(), weight }),
                    }
                    // All at 1 again: alike, as with none listed.
                    if spawn.variants.len() == names.len() && spawn.variants.iter().all(|v| v.weight == 1.0) {
                        spawn.variants.clear();
                    }
                    true
                }
                ("tint", _) => set(&mut spawn.tint),
                ("normals up", _) => set(&mut spawn.normals_up),
                ("fade mode", PropertyValue::Text(text)) => {
                    spawn.fade_mode = match text.as_str() {
                        "shrink" => FadeMode::Shrink,
                        "thin" => FadeMode::Thin,
                        _ => return false,
                    };
                    true
                }
                (name, value) => {
                    let bool_of = |v: &PropertyValue| match v {
                        PropertyValue::Bool(b) => Some(*b),
                        _ => None,
                    };
                    set_param("shadows", &mut spawn.shadows, name, value, bool_of)
                        .or_else(|| set_float_param("wind", &mut spawn.wind, name, value, 0.0))
                        .or_else(|| set_float_param("fade", &mut spawn.fade, name, value, 0.0))
                        .or_else(|| set_float_param("density", &mut spawn.density, name, value, 0.0))
                        .unwrap_or(false)
                }
            },
            _ => false,
        }
    }
}

/// `Filter: Biome`'s properties: `biome <name>`, its weight.
const BIOME_PREFIX: &str = "biome ";
/// `Spawn mesh`'s properties: `variant <name>`, how often it is planted.
const VARIANT_PREFIX: &str = "variant ";

/// An older file's single `biome` moved into the list, before the list is
/// changed.
fn take_old_biome(biome: &mut String, biomes: &mut Vec<BiomeShare>) {
    if !biome.is_empty() {
        if biomes.is_empty() {
            biomes.push(BiomeShare { biome: biome.clone(), weight: 1.0 });
        }
        biome.clear();
    }
}

impl SpawnMesh {
    /// The variants of its model asset, as its sidecar lists them; none
    /// when it names one variant, has no asset or the asset is missing.
    pub fn variant_names(&self) -> Vec<String> {
        let Some(asset) = &self.asset else { return Vec::new() };
        if asset.part.is_some() {
            return Vec::new();
        }
        let database = crate::core::assets::database();
        match database.get(asset.id).map(|entry| &entry.meta.kind) {
            Some(crate::core::assets::AssetKind::Model(model)) => model.variants.iter().map(|v| v.name.clone()).collect(),
            _ => Vec::new(),
        }
    }
}

/// Undo and redo for a graph being edited: whole graphs (they are small).
#[derive(Default)]
pub struct GraphHistory {
    past: Vec<ScatterGraph>,
    future: Vec<ScatterGraph>,
}

/// Steps kept to undo.
const HISTORY_LIMIT: usize = 200;

impl GraphHistory {
    /// Note the graph as it was before an edit.
    pub fn record(&mut self, before: &ScatterGraph) {
        if self.past.last() == Some(before) {
            return;
        }
        self.past.push(before.clone());
        if self.past.len() > HISTORY_LIMIT {
            self.past.remove(0);
        }
        self.future.clear();
    }

    /// Go back one edit; returns whether there was one.
    pub fn undo(&mut self, graph: &mut ScatterGraph) -> bool {
        let Some(before) = self.past.pop() else {
            return false;
        };
        self.future.push(std::mem::replace(graph, before));
        true
    }

    /// Redo an edit undone; returns whether there was one.
    pub fn redo(&mut self, graph: &mut ScatterGraph) -> bool {
        let Some(after) = self.future.pop() else {
            return false;
        };
        self.past.push(std::mem::replace(graph, after));
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.past.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }
}
