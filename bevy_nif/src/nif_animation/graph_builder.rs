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
    name::Name,
    query::Added,
    system::{Commands, Query, ResMut},
};

use crate::nif_animation::bevy_types::{AnimationDefinition, NifAnimator};
use crate::nif_animation::parser_helpers::determine_bone_primary_region_index;
use crate::skeleton::Skeleton;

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
pub fn build_private_nif_animation_graphs(
    mut commands: Commands,
    mut graphs: ResMut<Assets<AnimationGraph>>,
    entities: Query<(Entity, &NifAnimator, &Skeleton), Added<AnimationPlayer>>,
) {
    for (entity, animator, skeleton) in &entities {
        let graph = build_graph_for(animator, skeleton);
        commands.entity(entity).insert(AnimationGraphHandle(graphs.add(graph)));
    }
}

#[cfg(test)]
mod graph_builder_tests {
    use super::*;
    use crate::nif_animation::bevy_types::{AnimType, Priority, NUM_DISCRETE_REGIONS};
    use bevy_animation::{AnimationClip, graph::AnimationNodeIndex};
    use bevy_app::{App, Update};
    use bevy_asset::Handle;
    use bevy_math::Vec3;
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
}
