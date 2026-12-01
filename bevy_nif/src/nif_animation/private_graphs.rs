//! Per-instance [`AnimationGraph`] isolation for NIF entities.
//!
//! At load time, bevy_nif registers each NIF's animation graph as a labeled
//! sub-asset of the NIF's world asset under a fixed label (see
//! [`super::animation_setup_system`]), and installs the corresponding
//! [`AnimationGraphHandle`] on the root entity of the stored world data.
//! Every entity instantiated from that NIF (two players using the same
//! character, duplicate NPCs, ...) therefore holds a handle to the SAME
//! graph asset.
//!
//! Anything that writes per-entity node state (per-region blend masks,
//! weights, ...) through that handle clobbers every sibling sharing the
//! graph, freezing their animations in place.
//!
//! [`give_private_nif_animation_graphs`] fixes this by retargeting each
//! animated NIF root to a private clone of its graph as soon as the
//! instance enters the live world. This is safe because bevy 0.20's
//! `AnimationPlayer` holds no graph field — all per-frame graph lookups
//! (bevy's own advance system included) go through the entity's
//! `AnimationGraphHandle` component, and bevy's `thread_animation_graphs`
//! picks newly added graphs up via `AssetEvent::Added`.

use bevy_animation::graph::{AnimationGraph, AnimationGraphHandle};
use bevy_asset::Assets;
use bevy_ecs::{
    component::Component,
    entity::Entity,
    query::{With, Without},
    system::{Commands, Query, ResMut},
};
use crate::nif_animation::NifAnimator;

/// Marker: this entity's [`AnimationGraphHandle`] has been retargeted to a
/// private clone of its graph (see [`give_private_nif_animation_graphs`]).
#[derive(Component, Debug)]
pub struct PrivateNifAnimationGraph;

/// Retargets every animated NIF entity to a private clone of its
/// [`AnimationGraph`], so per-entity node writes (blend masks, weights) can
/// no longer clobber sibling entities instantiated from the same NIF model.
///
/// Runs every frame but only acts on entities that have not been retargeted
/// yet; if the graph asset is not loaded yet, the entity is retried next
/// frame. The original shared (template) graph is left intact.
pub fn give_private_nif_animation_graphs(
    mut commands: Commands,
    mut graphs: ResMut<Assets<AnimationGraph>>,
    mut entities: Query<
        (Entity, &mut AnimationGraphHandle),
        (With<NifAnimator>, Without<PrivateNifAnimationGraph>),
    >,
) {
    for (entity, mut graph_handle) in &mut entities {
        // Clone the graph this entity currently points at (the shared NIF
        // template graph) and retarget it. If the asset isn't loaded yet,
        // retry next frame.
        let private = match graphs.get(&graph_handle.0).cloned() {
            Some(graph) => graphs.add(graph),
            None => continue,
        };
        graph_handle.0 = private;
        commands.entity(entity).insert(PrivateNifAnimationGraph);
    }
}

#[cfg(test)]
mod private_graph_tests {
    use super::*;
    use crate::nif_animation::bevy_types::{Priority, NUM_DISCRETE_REGIONS};
    use bevy_animation::AnimationPlayer;
    use bevy_app::{App, Update};
    use std::collections::HashMap;

    fn test_animator() -> NifAnimator {
        NifAnimator {
            animation_definitions: HashMap::new(),
            active_animations: HashMap::new(),
            active_regions: [Priority::default(); NUM_DISCRETE_REGIONS],
            text_key_events: HashMap::new(),
        }
    }

    /// Reproduces the remote-charge freeze mechanism in miniature: two
    /// entities instantiated from the same NIF share one graph asset, so a
    /// node write through one handle is visible through the other. After
    /// `give_private_nif_animation_graphs` the handles must point at
    /// distinct assets and writes must stay isolated.
    #[test]
    fn private_graphs_isolate_sibling_entities() {
        let mut app = App::new();
        // The system under test only needs the `Assets` resource itself.
        app.init_resource::<Assets<AnimationGraph>>();
        app.add_systems(Update, give_private_nif_animation_graphs);

        // One shared graph (what bevy_nif produces per NIF) + two entities
        // pointing at it, as WorldAssetRoot instantiation does.
        let shared = app
            .world_mut()
            .resource_mut::<Assets<AnimationGraph>>()
            .add(AnimationGraph::new());
        let e1 = app
            .world_mut()
            .spawn((
                AnimationPlayer::default(),
                AnimationGraphHandle(shared.clone()),
                test_animator(),
            ))
            .id();
        let e2 = app
            .world_mut()
            .spawn((
                AnimationPlayer::default(),
                AnimationGraphHandle(shared.clone()),
                test_animator(),
            ))
            .id();

        app.update();

        // Both retargeted to distinct private copies, and marked.
        let (h1, h2) = {
            let world = app.world();
            let h1 = world.entity(e1).get::<AnimationGraphHandle>().unwrap();
            let h2 = world.entity(e2).get::<AnimationGraphHandle>().unwrap();
            assert!(world.entity(e1).contains::<PrivateNifAnimationGraph>());
            assert!(world.entity(e2).contains::<PrivateNifAnimationGraph>());
            (h1.0.clone(), h2.0.clone())
        };
        assert_ne!(h1.id(), h2.id(), "siblings must own separate graphs");
        assert_ne!(
            h1.id(),
            shared.id(),
            "the shared template graph must stay intact"
        );

        // Baseline node weight through entity 2's handle.
        let w2_before = {
            let graphs = app.world().resource::<Assets<AnimationGraph>>();
            let g2 = graphs.get(&h2).unwrap();
            let idx = g2
                .nodes()
                .next()
                .expect("graph has at least the root node");
            g2.get(idx).unwrap().weight
        };

        // A mask-style node write through entity 1's handle only.
        {
            let mut graphs = app.world_mut().resource_mut::<Assets<AnimationGraph>>();
            let mut g1 = graphs.get_mut(&h1).unwrap();
            let idx = g1
                .nodes()
                .next()
                .expect("graph has at least the root node");
            g1.get_mut(idx).unwrap().weight = 0.123;
        }

        let (w1, w2) = {
            let graphs = app.world().resource::<Assets<AnimationGraph>>();
            let g1 = graphs.get(&h1).unwrap();
            let g2 = graphs.get(&h2).unwrap();
            let i1 = g1.nodes().next().unwrap();
            let i2 = g2.nodes().next().unwrap();
            (g1.get(i1).unwrap().weight, g2.get(i2).unwrap().weight)
        };
        assert!(
            (w1 - 0.123).abs() < f32::EPSILON,
            "write through entity 1's handle must be visible there"
        );
        assert_eq!(
            w2, w2_before,
            "write through entity 1's handle leaked into entity 2's graph"
        );

        // Idempotent: a further update must not re-clone marked entities.
        app.update();
        let world = app.world();
        assert_eq!(
            world.entity(e1).get::<AnimationGraphHandle>().unwrap().0.id(),
            h1.id(),
            "system must not re-clone marked entities"
        );
    }
}
