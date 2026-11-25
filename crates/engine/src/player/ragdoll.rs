//! A character gone limp: its skeleton follows bodies the physics moves
//! (a ragdoll), not its animation.
//!
//! `Ragdoll::start` puts a capsule on each main bone of the model as it is
//! posed now (pelvis, chest, head, upper and lower arms and legs; Mixamo
//! names), joins them with ball joints that bend only so far, and sets
//! them moving (`push`: a blow, a vehicle). Every frame after, the
//! component poses the model from them: each driven bone where its body
//! is, the bones between them as they were. The entity itself stays where
//! it was when the ragdoll started (the bodies are in the world).
//!
//! The capsules collide with the world, not with each other (`GROUP`).
//! Remove the component (or the entity) to take them out of the physics.

use cgmath::{EuclideanSpace, InnerSpace, Matrix4, Point3, Quaternion, SquareMatrix, Transform, Vector3};
use rapier3d::prelude::{
    ColliderBuilder, Group, ImpulseJointHandle, InteractionGroups, InteractionTestMode, JointAxis, RigidBodyBuilder,
    RigidBodyHandle, SphericalJointBuilder,
};

use crate::core::{
    entity::{
        component::{model_component::ModelComponent, Component},
        Entity,
    },
    model::{ik::Skeleton, Model},
    physics::physics_engine::PhysicsEngine,
    scene::Scene,
};

/// The collision group of ragdoll parts: they do not collide with each
/// other (joined parts overlap at their joints).
pub const GROUP: Group = Group::GROUP_29;

/// A part: the bone it moves (base name), the bone its capsule reaches to,
/// its radius (m), its mass (kg), the part it hangs on, and how far its
/// joint bends each way (radians).
const PARTS: [(&str, &str, f32, f32, Option<&str>, f32); 11] = [
    ("Hips", "Spine", 0.13, 12.0, None, 0.0),
    ("Spine1", "Neck", 0.14, 14.0, Some("Hips"), 0.5),
    ("Head", "HeadTop_End", 0.1, 5.0, Some("Spine1"), 0.7),
    ("LeftUpLeg", "LeftLeg", 0.08, 8.0, Some("Hips"), 1.3),
    ("LeftLeg", "LeftFoot", 0.06, 4.0, Some("LeftUpLeg"), 1.2),
    ("RightUpLeg", "RightLeg", 0.08, 8.0, Some("Hips"), 1.3),
    ("RightLeg", "RightFoot", 0.06, 4.0, Some("RightUpLeg"), 1.2),
    ("LeftArm", "LeftForeArm", 0.05, 2.5, Some("Spine1"), 1.5),
    ("LeftForeArm", "LeftHand", 0.045, 1.5, Some("LeftArm"), 1.3),
    ("RightArm", "RightForeArm", 0.05, 2.5, Some("Spine1"), 1.5),
    ("RightForeArm", "RightHand", 0.045, 1.5, Some("RightArm"), 1.3),
];

struct Part {
    /// The skeleton joint it moves.
    joint: usize,
    body: RigidBodyHandle,
    /// The bone's world transform in the body's frame.
    offset: Matrix4<f32>,
}

pub struct Ragdoll {
    parts: Vec<Part>,
    joints: Vec<ImpulseJointHandle>,
    skeleton: Skeleton,
    /// The model's root in the world when it started (the entity stays).
    root: Matrix4<f32>,
    /// Every part at rest, and the model posed so: nothing to do.
    settled: bool,
}

fn base(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

fn to_vector(v: Vector3<f32>) -> rapier3d::math::Vector {
    rapier3d::math::Vector::new(v.x, v.y, v.z)
}

fn body_matrix(physics: &PhysicsEngine, body: RigidBodyHandle) -> Option<Matrix4<f32>> {
    let rb = physics.rigid_bodies.get(body)?;
    let (t, r) = (rb.translation(), rb.rotation());
    Some(Matrix4::from_translation(Vector3::new(t.x, t.y, t.z)) * Matrix4::from(Quaternion::new(r.w, r.x, r.y, r.z)))
}

/// The world transforms of `skeleton`'s joints under `root`.
fn worlds(skeleton: &Skeleton, root: &Matrix4<f32>) -> Vec<Matrix4<f32>> {
    let mut out: Vec<Matrix4<f32>> = Vec::with_capacity(skeleton.joints.len());
    for joint in &skeleton.joints {
        let parent = joint.parent.map_or(*root, |p| out[p]);
        out.push(parent * joint.local);
    }
    out
}

impl Ragdoll {
    /// Go limp: `model` as it is posed now, drawn at `entity_transform`,
    /// its parts moving at `push` (m/s) plus a little spin. `None` for a
    /// model without the bones.
    pub fn start(physics: &mut PhysicsEngine, model: &Model, entity_transform: &Matrix4<f32>, push: Vector3<f32>) -> Option<Self> {
        let skeleton = model.skeleton()?;
        let root = model.root_transform(entity_transform);
        let world = worlds(&skeleton, &root);
        let find = |name: &str| skeleton.joints.iter().position(|j| base(&j.name) == name);
        let groups = InteractionGroups::new(GROUP, Group::ALL.difference(GROUP), InteractionTestMode::And);
        let mut parts: Vec<(&str, Part, Quaternion<f32>, f32)> = Vec::new();
        let mut joints = Vec::new();
        for (name, end, radius, mass, parent, bend) in PARTS {
            let (Some(j), Some(e)) = (find(name), find(end)) else { continue };
            let start = Point3::from_vec(world[j].w.truncate());
            let stop = Point3::from_vec(world[e].w.truncate());
            let along = stop - start;
            let length = along.magnitude();
            if length < 0.02 {
                continue;
            }
            let turn = Quaternion::from_arc(Vector3::unit_y(), along / length, None);
            let middle = start + along * 0.5;
            let frame = Matrix4::from_translation(middle.to_vec()) * Matrix4::from(turn);
            let offset = frame.invert()? * world[j];
            // Moving as pushed, the far parts a little more (a turn).
            let lean = (middle.y - root.w.y).max(0.0) * 0.4;
            let body = RigidBodyBuilder::dynamic()
                .translation(to_vector(middle.to_vec()))
                .rotation(rapier3d::math::Rotation::from_xyzw(turn.v.x, turn.v.y, turn.v.z, turn.s).to_scaled_axis())
                .linvel(to_vector(push * (1.0 + lean)))
                .linear_damping(0.1)
                .angular_damping(0.8)
                .ccd_enabled(true)
                .build();
            let body = physics.add_rigid_body(body);
            let half = (length * 0.5 - radius).max(0.01);
            let volume = std::f32::consts::PI * radius * radius * (2.0 * half + 4.0 / 3.0 * radius);
            let collider = ColliderBuilder::capsule_y(half, radius)
                .density(mass / volume.max(1e-6))
                .friction(0.8)
                .restitution(0.0)
                .collision_groups(groups)
                .build();
            physics.add_collider(collider, Some(body));
            // Hung on its parent at its own start, bending so far from how
            // it lies now.
            if let Some((_, parent_part, parent_turn, _)) = parent.and_then(|p| parts.iter().find(|(n, ..)| *n == p)) {
                let parent_frame = body_matrix(physics, parent_part.body)?;
                let anchor1 = parent_frame.invert()?.transform_point(start);
                let anchor2 = frame.invert()?.transform_point(start);
                let relative = parent_turn.conjugate() * turn;
                let frame1 = rapier3d::math::Pose::from_parts(
                    rapier3d::math::Vector::new(anchor1.x, anchor1.y, anchor1.z),
                    rapier3d::math::Rotation::from_xyzw(relative.v.x, relative.v.y, relative.v.z, relative.s),
                );
                let frame2 = rapier3d::math::Pose::from_parts(
                    rapier3d::math::Vector::new(anchor2.x, anchor2.y, anchor2.z),
                    rapier3d::math::Rotation::IDENTITY,
                );
                let joint = SphericalJointBuilder::new()
                    .local_frame1(frame1)
                    .local_frame2(frame2)
                    .contacts_enabled(false)
                    .limits(JointAxis::AngX, [-bend, bend])
                    .limits(JointAxis::AngY, [-bend * 0.5, bend * 0.5])
                    .limits(JointAxis::AngZ, [-bend, bend])
                    .build();
                joints.push(physics.impulse_joints.insert(parent_part.body, body, joint, true));
            }
            parts.push((name, Part { joint: j, body, offset }, turn, mass));
        }
        if parts.is_empty() {
            return None;
        }
        Some(Self { parts: parts.into_iter().map(|(_, part, _, _)| part).collect(), joints, skeleton, root, settled: false })
    }

    /// The bodies of the parts.
    pub fn bodies(&self) -> impl Iterator<Item = RigidBodyHandle> + '_ {
        self.parts.iter().map(|part| part.body)
    }

    /// Pose `model` from the bodies: each driven bone where its body is,
    /// the others as they were under their parents.
    pub fn pose(&mut self, physics: &PhysicsEngine, model: &mut Model) {
        // At rest it stays as it was last posed (a new pose would have the
        // ray traced shadows skin it again).
        let resting = self.parts.iter().all(|part| physics.rigid_bodies.get(part.body).is_none_or(|rb| rb.is_sleeping()));
        if resting && self.settled {
            return;
        }
        self.settled = resting;
        let driven: Vec<Option<Matrix4<f32>>> = {
            let mut out = vec![None; self.skeleton.joints.len()];
            for part in &self.parts {
                if let Some(frame) = body_matrix(physics, part.body) {
                    out[part.joint] = Some(frame * part.offset);
                }
            }
            out
        };
        let mut world: Vec<Matrix4<f32>> = Vec::with_capacity(self.skeleton.joints.len());
        for (index, joint) in self.skeleton.joints.iter_mut().enumerate() {
            let parent = joint.parent.map_or(self.root, |p| world[p]);
            let here = driven[index].unwrap_or(parent * joint.local);
            if driven[index].is_some() {
                if let Some(inverse) = parent.invert() {
                    joint.local = inverse * here;
                }
            }
            world.push(here);
        }
        model.apply_skeleton(&self.skeleton);
    }

    /// Take the parts out of the physics.
    pub fn remove(&mut self, physics: &mut PhysicsEngine) {
        for joint in self.joints.drain(..) {
            physics.impulse_joints.remove(joint, false);
        }
        for part in self.parts.drain(..) {
            physics.remove_rigid_body(part.body);
        }
    }
}

impl Component for Ragdoll {
    fn update(&mut self, scene: &mut Scene, entity: &mut Entity, _: f64) {
        if let Some(model) = entity.get_component_mut::<ModelComponent>() {
            self.pose(&scene.physics_engine, model.get_model_mut());
        }
    }

    fn handle_event(&mut self, _: &mut glfw::Glfw, _: &mut glfw::Window, _: &glfw::WindowEvent) {}

    fn display_name(&self) -> String {
        "Ragdoll".into()
    }

    fn on_remove(&mut self, physics: &mut PhysicsEngine) {
        self.remove(physics);
    }
}
