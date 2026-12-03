//! Per-instance [`AnimationGraph`] construction for NIF entities — mirrors
//! bevy's standard glTF animation pattern (see the `setup_animation_graph`
//! systems in `bevy/examples/animation/animation_masks.rs` /
//! `animation_player.rs`): the bevy_gltf loader itself builds NO graph — only
//! shared [`AnimationClip`] assets + an `AnimationPlayer` on the scene — and
//! each player's private graph is built per instance at setup/spawn time.
//!
//! The loader ([`super::animation_setup_system`]) builds NO [`AnimationGraph`]
//! at load time. It stores only shared, immutable [`AnimationClip`] sub-assets,
//! an `NifAnimator` (which records a deterministic node index per clip), the
//! per-model `Skeleton`, and a plain `AnimationPlayer` on the stored world
//! root.
//!
//! Every entity later spawned from the NIF's world asset passes through
//! [`build_private_nif_animation_graphs`] exactly once (guarded by
//! `Added<AnimationPlayer>` — the world-asset spawner copies the loader's
//! components onto each new instance) and there builds its OWN private
//! [`AnimationGraph`] asset: the same `root -> blend(0.5) -> clips` topology,
//! the same region mask groups, and clips added in ascending
//! `AnimationDefinition::node_index` order (which is exactly the order the
//! loader assigned indices, 0 = root, 1 = blend, 2.. = clips in parse order),
//! so the node indices recorded at load time stay valid against the rebuilt
//! graph.
//!
//! Per-node mutable state (per-region blend masks, weights) lives only in
//! each instance's own graph asset, so a write through one entity's
//! [`AnimationGraphHandle`] can never clobber sibling entities spawned from
//! the same model. No graph data crosses the world-asset serialization
//! boundary: clips are shared assets; the graph is rebuilt from `NifAnimator`
//! + `Skeleton` data that each instance already carries.

use bevy_animation::{
    AnimationPlayer, AnimationTargetId,
    graph::{AnimationGraph, AnimationGraphHandle},
};
use bevy_asset::Assets;
use bevy_ecs::{
    entity::Entity,
    hierarchy::ChildOf,
    name::Name,
    query::Added,
    system::{Commands, Query, Res, ResMut},
};

use crate::nif_animation::bevy_types::{AnimationDefinition, NifAnimator};
use crate::nif_animation::parser_helpers::determine_bone_primary_region_index;
use crate::skeleton::{Skeleton, SkeletonMap};

/// Builds the per-instance [`AnimationGraph`] for one NIF root:
/// `root -> blend(0.5) -> every clip`, plus region mask groups for all bones.
///
/// Clip nodes are added in ascending `AnimationDefinition::node_index` order
/// (the loader's own assignment order), so the stored `node_index` values —
/// used by gameplay systems to write per-region node masks — remain valid
/// against the rebuilt graph.
pub fn build_graph_for(animator: &NifAnimator, skeleton: &Skeleton) -> AnimationGraph {
    let mut graph = AnimationGraph::new();
    let root_blend_node = graph.add_blend(0.5, graph.root);

    // Region mask groups — same rule the loader used (see
    // `determine_bone_primary_region_index`), recomputed from this instance's
    // own `Skeleton`. Bone target ids are deterministic
    // (`AnimationTargetId::from_name`), so no target ids need to be stored.
    for bone in &skeleton.bones {
        let region_idx = determine_bone_primary_region_index(&bone.name, skeleton);
        graph.add_target_to_mask_group(
            AnimationTargetId::from_name(&Name::new(bone.name.clone())),
            // Plain 0..=3 region index. bevy's `add_target_to_mask_group`
            // shifts internally (`|= 1 << mask_group`), so the index goes in
            // unshifted — do NOT pre-shift here (double shift = wrong group).
            region_idx as u32,
        );
    }

    let mut definitions: Vec<&AnimationDefinition> =
        animator.animation_definitions.values().collect();
    definitions.sort_by_key(|def| def.node_index);
    for def in definitions {
        graph.add_clip(def.clip_handle.clone(), 1.0, root_blend_node);
    }

    graph
}

/// One-shot per-spawned-instance graph builder (runs in `Update`).
///
/// Fires exactly once per entity — on the first frame after the entity is
/// spawned with an [`AnimationPlayer`] (the world-asset spawner copies the
/// loader's components onto each new instance) — and inserts that entity's
/// private [`AnimationGraphHandle`]. From then on the entity's node state
/// (masks, weights) is private; sibling entities from the same NIF each own a
/// separate graph asset.
///
/// Skeleton source: the instance's bones are MOVED into
/// [`SkeletonMap::entity_to_skeleton`] by the `WorldInstanceReady` observer
/// (`attach_parts::insert_into_skeleton_map`, `std::mem::take`) BEFORE this
/// first-frame query runs, so the entity's own `Skeleton` component is
/// bone-drained by build time. The map (keyed by the instance root, i.e. this
/// entity or its parent) is the authoritative source; the component is only
/// a fallback. Building from the drained component is what produced the
/// 50/50 blend: empty mask groups let every clip write every bone.
pub fn build_private_nif_animation_graphs(
    mut commands: Commands,
    mut graphs: ResMut<Assets<AnimationGraph>>,
    skeleton_map: Res<SkeletonMap>,
    entities: Query<
        (Entity, &NifAnimator, &Skeleton, Option<&ChildOf>),
        Added<AnimationPlayer>,
    >,
) {
    for (entity, animator, component_skeleton, child_of) in &entities {
        let full_skeleton = skeleton_map
            .entity_to_skeleton
            .get(&entity)
            .or_else(|| child_of.and_then(|c| skeleton_map.entity_to_skeleton.get(&c.0)));
        let graph = match full_skeleton {
            Some(s) if !s.bones.is_empty() => build_graph_for(animator, s),
            // Fallback: the component itself (possibly bone-drained) — keeps
            // non-world-asset spawn paths working as before.
            _ => build_graph_for(animator, component_skeleton),
        };
        commands.entity(entity).insert(AnimationGraphHandle(graphs.add(graph)));
    }
}

#[cfg(test)]
mod graph_builder_tests {
    use super::*;
    use crate::nif_animation::bevy_types::{
        AnimType, Priority, REGION_INDEX_LEFT_ARM, REGION_INDEX_LOWER_BODY,
        REGION_INDEX_RIGHT_ARM, REGION_INDEX_TORSO, NUM_DISCRETE_REGIONS,
    };
    use crate::nif_animation::parser_helpers::{
        determine_bone_primary_region_index, make_bevy_curve,
    };
    use bevy_animation::{
        animated_field, animation_curves::AnimatableCurve, AnimatedBy, AnimationClip,
        AnimationPlugin, AnimationPlayer, AnimationTargetId, graph::AnimationNodeIndex,
    };
    use bevy::prelude::{App, GlobalTransform, MinimalPlugins, Transform, Update};
    use bevy_asset::Handle;
    use bevy_math::{Quat, Vec3};
    use std::collections::HashMap;

    fn test_skeleton() -> Skeleton {
        let mut skeleton = Skeleton::new();
        skeleton.add_bone(Entity::from_bits(1), "Bip01".to_string(), None);
        skeleton.add_bone(
            Entity::from_bits(2),
            "Bip01 Spine1".to_string(),
            Some("Bip01"),
        );
        skeleton.add_bone(
            Entity::from_bits(3),
            "Bip01 L Clavicle".to_string(),
            Some("Bip01 Spine1"),
        );
        skeleton
    }

    /// Mimics the loader's index assignment: 0 = root, 1 = blend,
    /// 2.. = clips (parse order). Deliberately inserted out of order into the
    /// `HashMap` to prove the builder re-sorts by `node_index`.
    fn test_animator(handle_a: Handle<AnimationClip>, handle_b: Handle<AnimationClip>) -> NifAnimator {
        let mut definitions = HashMap::new();
        definitions.insert(
            "RunForward_loop".to_string(),
            AnimationDefinition {
                node_index: AnimationNodeIndex::new(2),
                clip_handle: handle_a,
                anim_type: AnimType::Loop,
                next_clip_name: None,
                duration: 1.0,
                base_velocity: Vec3::ZERO,
                root_translation_curve: None,
                combat_anim_data: None,
            },
        );
        definitions.insert(
            "Attack01".to_string(),
            AnimationDefinition {
                node_index: AnimationNodeIndex::new(3),
                clip_handle: handle_b,
                anim_type: AnimType::Intro,
                next_clip_name: None,
                duration: 1.5,
                base_velocity: Vec3::ZERO,
                root_translation_curve: None,
                combat_anim_data: None,
            },
        );
        NifAnimator {
            animation_definitions: definitions,
            active_animations: HashMap::new(),
            active_regions: [Priority::default(); NUM_DISCRETE_REGIONS],
            text_key_events: HashMap::new(),
        }
    }

    /// The rebuilt graph must match the loader's topology exactly: clip node
    /// indices recorded at load time must resolve against the runtime graph,
    /// and every bone must land in its region's mask group.
    #[test]
    fn rebuilt_graph_matches_loader_node_indices_and_mask_groups() {
        let mut app = App::new();
        app.init_resource::<Assets<AnimationClip>>();
        app.init_resource::<SkeletonMap>();
        let (ha, hb) = {
            let mut assets = app.world_mut().resource_mut::<Assets<AnimationClip>>();
            (assets.add(AnimationClip::default()), assets.add(AnimationClip::default()))
        };
        let skeleton = test_skeleton();
        let graph = build_graph_for(&test_animator(ha, hb), &skeleton);

        // Node indices: 0 = root, 1 = blend, 2..3 = the two clips, in
        // node_index order regardless of HashMap iteration order.
        let root = graph.root;
        let blend = AnimationNodeIndex::new(1);
        assert!(graph.get(root).is_some(), "root node must exist");
        assert!(graph.get(blend).is_some(), "blend node must be index 1");
        assert!(graph.get(AnimationNodeIndex::new(2)).is_some());
        assert!(graph.get(AnimationNodeIndex::new(3)).is_some());
        assert!(graph.get(AnimationNodeIndex::new(4)).is_none(), "no extra nodes");

        // Mask groups: all four bones present.
        for name in ["Bip01", "Bip01 Spine1", "Bip01 L Clavicle"] {
            let target = AnimationTargetId::from_name(&Name::new(name.to_string()));
            assert!(graph.mask_groups.get(&target).is_some(), "bone {name} missing from mask groups");
        }
    }

    /// Two entities instantiated from the same NIF (same `NifAnimator` +
    /// `Skeleton`, as WorldAssetRoot instantiation produces) must end up with
    /// distinct private graph assets, and a node write through one entity's
    /// handle must not leak into the sibling's graph.
    #[test]
    fn siblings_get_isolated_private_graphs() {
        let mut app = App::new();
        app.init_resource::<Assets<AnimationGraph>>();
        app.init_resource::<Assets<AnimationClip>>();
        app.init_resource::<SkeletonMap>();
        app.add_systems(Update, build_private_nif_animation_graphs);

        let (ha, hb) = {
            let mut assets = app.world_mut().resource_mut::<Assets<AnimationClip>>();
            (assets.add(AnimationClip::default()), assets.add(AnimationClip::default()))
        };
        let skeleton = test_skeleton();

        // Spawned WITHOUT an AnimationGraphHandle, exactly like v3 world
        // instances (the loader no longer inserts one). `NifAnimator`/
        // `Skeleton` are not `Clone`, so build a second instance — the World
        // asset spawner materializes each instance independently anyway.
        let animator1 = test_animator(ha.clone(), hb.clone());
        let animator2 = test_animator(ha, hb);
        let e1 = app
            .world_mut()
            .spawn((AnimationPlayer::default(), animator1, skeleton))
            .id();
        let e2 = app
            .world_mut()
            .spawn((AnimationPlayer::default(), animator2, test_skeleton()))
            .id();

        app.update();

        let (h1, h2) = {
            let world = app.world();
            (
                world.entity(e1).get::<AnimationGraphHandle>().cloned().unwrap().0,
                world.entity(e2).get::<AnimationGraphHandle>().cloned().unwrap().0,
            )
        };
        assert_ne!(h1.id(), h2.id(), "siblings must own separate graphs");

        // Per-entity node write through entity 1's graph only.
        {
            let mut graphs = app.world_mut().resource_mut::<Assets<AnimationGraph>>();
            graphs.get_mut(&h1).unwrap().get_mut(AnimationNodeIndex::new(1)).unwrap().weight = 0.123;
        }
        let (w1, w2) = {
            let graphs = app.world().resource::<Assets<AnimationGraph>>();
            (
                graphs.get(&h1).unwrap().get(AnimationNodeIndex::new(1)).unwrap().weight,
                graphs.get(&h2).unwrap().get(AnimationNodeIndex::new(1)).unwrap().weight,
            )
        };
        assert!((w1 - 0.123).abs() < f32::EPSILON, "write must be visible on entity 1");
        assert_eq!(w2, 0.5, "write must NOT leak into entity 2's graph");

        // One-shot: a further update must not re-build / re-clone.
        app.update();
        assert_eq!(
            app.world().entity(e1).get::<AnimationGraphHandle>().unwrap().0.id(),
            h1.id(),
            "system must be one-shot per entity (Added<AnimationPlayer> guard)"
        );
    }

    // ---- Headless end-to-end mask pipeline test ---------------------------------
    //
    // Mirrors the client's `recalculate_and_apply_masks` writes against the REAL
    // builder topology (root -> blend(0.5) -> clips) and verifies, with actual
    // evaluation frames, that:
    //   1. two active clips with NO masks blend 50/50 (control: the test can
    //      detect a mix),
    //   2. applying the client's per-region mask bits makes the region winner
    //      win each bone at FULL strength (no 50/50),
    //   3. a single active clip through blend(0.5) evaluates at full strength.

    const TEST_BONES: [&str; 4] = [
        "Bip01", // lower body (region 0)
        "Bip01 Spine1", // torso (region 1)
        "Bip01 L Clavicle", // left arm (region 2)
        "Bip01 R Clavicle", // right arm (region 3)
    ];

    fn mask_test_skeleton() -> Skeleton {
        let mut skeleton = Skeleton::new();
        for (i, name) in TEST_BONES.iter().enumerate() {
            skeleton.add_bone(Entity::from_bits(100 + i as u64), name.to_string(), None);
        }
        skeleton
    }

    fn pose_clip(poses: [Quat; 4]) -> AnimationClip {
        let mut clip = AnimationClip::default();
        for (i, name) in TEST_BONES.iter().enumerate() {
            let q = poses[i];
            // Constant pose over a long domain — stable for any small elapsed
            // time, and the 100s domain sets the clip duration.
            let curve = make_bevy_curve::<Quat>(&[(0.0, q), (100.0, q)]).expect("2-keyframe curve");
            clip.add_curve_to_target(
                AnimationTargetId::from_name(&Name::new(name.to_string())),
                AnimatableCurve::new(animated_field!(Transform::rotation), curve),
            );
        }
        clip
    }

    fn bone_rotation(world: &bevy_ecs::prelude::World, e: Entity) -> Quat {
        world.entity(e).get::<Transform>().unwrap().rotation
    }

    #[test]
    fn headless_mask_pipeline_end_to_end() {
        let mut app = App::new();
        app.init_resource::<SkeletonMap>();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(bevy_asset::AssetPlugin::default());
        app.add_plugins(bevy_transform::TransformPlugin::default());
        app.add_plugins(AnimationPlugin::default());
        app.add_systems(Update, build_private_nif_animation_graphs);

        // Ready (ha, node 2) vs walk (hb, node 3) — distinct poses per bone.
        let pose_a: [Quat; 4] = [
            Quat::from_rotation_x(0.5),
            Quat::from_rotation_x(0.6),
            Quat::from_rotation_x(0.7),
            Quat::from_rotation_x(0.8),
        ];
        let pose_b: [Quat; 4] = [
            Quat::from_rotation_y(1.0),
            Quat::from_rotation_y(1.1),
            Quat::from_rotation_y(1.2),
            Quat::from_rotation_y(1.3),
        ];
        let check_skeleton = mask_test_skeleton();
        let (ha, hb) = {
            let mut assets = app.world_mut().resource_mut::<Assets<AnimationClip>>();
            (assets.add(pose_clip(pose_a)), assets.add(pose_clip(pose_b)))
        };
        let root = app
            .world_mut()
            .spawn((
                AnimationPlayer::default(),
                test_animator(ha.clone(), hb.clone()),
                mask_test_skeleton(),
            ))
            .id();
        // NOTE: bevy 0.20 Entity bits must be NonZero — from_bits(0) panics.
        let mut real_bones = [Entity::from_bits(1); 4];
        {
            let world = app.world_mut();
            for (i, name) in TEST_BONES.iter().enumerate() {
                real_bones[i] = world
                    .spawn((
                        Transform::default(),
                        GlobalTransform::default(),
                        AnimationTargetId::from_name(&Name::new(name.to_string())),
                        AnimatedBy(root),
                    ))
                    .id();
            }
        }

        // Frame 1: builder inserts the private graph (root=0, blend=1, ha=2, hb=3).
        app.update();
        let graph_handle = {
            app.world()
                .entity(root)
                .get::<AnimationGraphHandle>()
                .cloned()
                .expect("private graph must be built")
        };

        // Sanity: mask groups land on the right regions (region bits used below).
        {
            let graph = app.world().resource::<Assets<AnimationGraph>>().get(&graph_handle).unwrap();
            for (i, name) in TEST_BONES.iter().enumerate() {
                let target = AnimationTargetId::from_name(&Name::new(name.to_string()));
                let expected_region = [
                    REGION_INDEX_LOWER_BODY,
                    REGION_INDEX_TORSO,
                    REGION_INDEX_LEFT_ARM,
                    REGION_INDEX_RIGHT_ARM,
                ][i];
                let got = determine_bone_primary_region_index(name, &check_skeleton);
                assert_eq!(got, expected_region, "region classification for {name}");
                let group = graph.mask_groups.get(&target).copied().unwrap_or(0);
                assert_eq!(
                    group,
                    1u64 << expected_region,
                    "mask group bit for {name} (got {group:#x})"
                );
            }
        }

        // Play both clips (both nodes active, default weights).
        let mut binding = app.world_mut().entity_mut(root);
        let mut player = binding
            .get_mut::<AnimationPlayer>()
            .expect("root has AnimationPlayer");
        player.play(AnimationNodeIndex::new(2));
        player.play(AnimationNodeIndex::new(3));

        // Frame 2: graph threaded; both clips unmasked -> 50/50 mix on every bone.
        app.update();

        let mix_check = |world: &bevy_ecs::prelude::World, e: Entity, i: usize| {
            let got = bone_rotation(world, e);
            let expected_mix = pose_a[i].slerp(pose_b[i], 0.5);
            let d_mix = got.angle_between(expected_mix);
            let d_a = got.angle_between(pose_a[i]);
            let d_b = got.angle_between(pose_b[i]);
            assert!(
                d_mix < 0.01,
                "{:?}: unmasked pair must be 50/50 (got angle {d_mix} rad from slerp; \
                 {d_a} from A, {d_b} from B)",
                TEST_BONES[i]
            );
            // And it must be a MIX, not either pure pose (distinctness guard).
            assert!(d_a > 0.1 && d_b > 0.1, "control must be a mix, not a pure pose");
        };
        {
            let world = app.world();
            for (i, e) in real_bones.iter().enumerate() {
                mix_check(world, *e, i);
            }
        }

        // Apply the client's mask writes: ha (ready) wins region 0 only;
        // hb (walk) wins regions 1..3. Exactly what `recalculate_and_apply_masks`
        // computes: reset all clip nodes to fully masked, then unmask each
        // winner's region bits.
        {
            let mut graphs = app.world_mut().resource_mut::<Assets<AnimationGraph>>();
            let mut graph = graphs.get_mut(&graph_handle).unwrap();
            graph.get_mut(AnimationNodeIndex::new(2)).unwrap().mask = !0;
            graph.get_mut(AnimationNodeIndex::new(3)).unwrap().mask = !0;
            // ready wins lower body:
            graph
                .get_mut(AnimationNodeIndex::new(2))
                .unwrap()
                .mask &= !(1u64 << REGION_INDEX_LOWER_BODY);
            // walk wins torso + both arms:
            let walk_regions = (1u64 << REGION_INDEX_TORSO)
                | (1u64 << REGION_INDEX_LEFT_ARM)
                | (1u64 << REGION_INDEX_RIGHT_ARM);
            graph
                .get_mut(AnimationNodeIndex::new(3))
                .unwrap()
                .mask &= !walk_regions;
            // (AssetMut drop queues AssetEvent::Modified -> re-thread next frame.)
        }

        // Two more frames: event drain + re-thread + evaluate.
        app.update();
        app.update();

        let winner_check = |world: &bevy_ecs::prelude::World, e: Entity, i: usize| {
            let got = bone_rotation(world, e);
            let expected = if i == REGION_INDEX_LOWER_BODY { pose_a[i] } else { pose_b[i] };
            let other = if i == REGION_INDEX_LOWER_BODY { pose_b[i] } else { pose_a[i] };
            let d_expected = got.angle_between(expected);
            let d_other = got.angle_between(other);
            assert!(
                d_expected < 0.01,
                "{:?}: masked winner must be full strength ({d_expected} rad from winner, {d_other} from loser)",
                TEST_BONES[i]
            );
            assert!(d_other > 0.1, "{:?}: loser must be excluded, not blended", TEST_BONES[i]);
        };
        {
            let world = app.world();
            for (i, e) in real_bones.iter().enumerate() {
                winner_check(world, *e, i);
            }
        }

        // Single active clip through blend(0.5) must be full strength.
        // (First reset masks: phase (b) left node 3 masked out of region 0,
        // which would correctly keep Bip01 at the stale pose A.)
        {
            let mut graphs = app.world_mut().resource_mut::<Assets<AnimationGraph>>();
            let mut graph = graphs.get_mut(&graph_handle).unwrap();
            graph.get_mut(AnimationNodeIndex::new(2)).unwrap().mask = 0;
            graph.get_mut(AnimationNodeIndex::new(3)).unwrap().mask = 0;
        }
        {
            let mut binding = app.world_mut().entity_mut(root);
            let mut player = binding
                .get_mut::<AnimationPlayer>()
                .expect("root has AnimationPlayer");
            player.stop_all();
            player.play(AnimationNodeIndex::new(3));
        }
        app.update();
        app.update();
        {
            let world = app.world();
            for (i, e) in real_bones.iter().enumerate() {
                let got = bone_rotation(world, *e);
                let d = got.angle_between(pose_b[i]);
                assert!(
                    d < 0.01,
                    "{:?}: lone clip through blend(0.5) must be full strength ({d} rad off)",
                    TEST_BONES[i]
                );
            }
        }
    }
}
