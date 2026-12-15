//! System parameter for computing up-to-date [`GlobalTransform`]s.

use bevy_ecs::{
    hierarchy::ChildOf,
    prelude::Entity,
    query::QueryEntityError,
    system::{Query, SystemParam},
};
use thiserror::Error;

use crate::components::{GlobalTransform, Transform};

/// System parameter for computing up-to-date [`GlobalTransform`]s.
///
/// Computing an entity's [`GlobalTransform`] can be expensive so it is recommended
/// you use the [`GlobalTransform`] component stored on the entity, unless you need
/// a [`GlobalTransform`] that reflects the changes made to any [`Transform`]s since
/// the last time the transform propagation systems ran.
#[derive(SystemParam)]
pub struct TransformHelper<'w, 's> {
    parent_query: Query<'w, 's, &'static ChildOf>,
    transform_query: Query<'w, 's, &'static Transform>,
}

impl<'w, 's> TransformHelper<'w, 's> {
    /// Computes the [`GlobalTransform`] of the given entity from the [`Transform`] component on it and its ancestors.
    pub fn compute_global_transform(
        &self,
        entity: Entity,
    ) -> Result<GlobalTransform, ComputeGlobalTransformError> {
        GlobalTransform::try_from_chain(|| {
            let own = self
                .transform_query
                .get(entity)
                .copied()
                .map_err(|err| map_error(err, false));
            let ancestors = self.parent_query.iter_ancestors(entity).map(|entity| {
                self.transform_query
                    .get(entity)
                    .copied()
                    .map_err(|err| map_error(err, true))
            });
            core::iter::once(own).chain(ancestors)
        })
    }
}

fn map_error(err: QueryEntityError, ancestor: bool) -> ComputeGlobalTransformError {
    use ComputeGlobalTransformError::*;
    match err {
        QueryEntityError::QueryDoesNotMatch(entity, _) => MissingTransform(entity),
        QueryEntityError::EntityDoesNotExist(error) => {
            if ancestor {
                MalformedHierarchy(error.entity)
            } else {
                NoSuchEntity(error.entity)
            }
        }
        QueryEntityError::AliasedMutability(_) => unreachable!(),
    }
}

/// Error returned by [`TransformHelper::compute_global_transform`].
#[derive(Debug, Error)]
pub enum ComputeGlobalTransformError {
    /// The entity or one of its ancestors is missing the [`Transform`] component.
    #[error("The entity {0:?} or one of its ancestors is missing the `Transform` component")]
    MissingTransform(Entity),
    /// The entity does not exist.
    #[error("The entity {0:?} does not exist")]
    NoSuchEntity(Entity),
    /// An ancestor is missing.
    /// This probably means that your hierarchy has been improperly maintained.
    #[error("The ancestor {0:?} is missing")]
    MalformedHierarchy(Entity),
}

#[cfg(test)]
mod tests {
    use alloc::{vec, vec::Vec};
    use core::f32::consts::TAU;

    use bevy_app::App;
    use bevy_ecs::{hierarchy::ChildOf, system::SystemState};
    use bevy_math::{Quat, Vec3};

    use crate::{
        components::{GlobalTransform, Transform},
        helper::TransformHelper,
        plugins::TransformPlugin,
    };

    #[test]
    fn match_transform_propagation_systems() {
        // Single transform
        match_transform_propagation_systems_inner(vec![Transform::from_translation(Vec3::X)
            .with_rotation(Quat::from_rotation_y(TAU / 4.))
            .with_scale(Vec3::splat(2.))]);

        // Transform hierarchy
        match_transform_propagation_systems_inner(vec![
            Transform::from_translation(Vec3::X)
                .with_rotation(Quat::from_rotation_y(TAU / 4.))
                .with_scale(Vec3::splat(2.)),
            Transform::from_translation(Vec3::Y)
                .with_rotation(Quat::from_rotation_z(TAU / 3.))
                .with_scale(Vec3::splat(1.5)),
            Transform::from_translation(Vec3::Z)
                .with_rotation(Quat::from_rotation_x(TAU / 2.))
                .with_scale(Vec3::splat(0.3)),
        ]);
    }

    #[test]
    fn match_transform_propagation_systems_with_zero_scale() {
        let transform = |scale| {
            Transform::from_xyz(1., 2., 3.)
                .with_rotation(Quat::from_rotation_z(TAU / 5.))
                .with_scale(scale)
        };
        let uneven = Vec3::new(2., 0.5, 1.);
        for scales in [
            vec![Vec3::ZERO, uneven],
            vec![uneven, Vec3::ZERO],
            vec![uneven, Vec3::ZERO, uneven, uneven],
            vec![uneven, Vec3::ZERO, uneven, Vec3::ZERO, Vec3::splat(1.0e8)],
            vec![uneven, Vec3::ZERO, Vec3::new(1.0e-20, 1.0e8, 1.)],
        ] {
            let (propagated, computed) =
                propagated_and_computed(scales.iter().copied().map(transform).collect());
            let (propagated, computed) = (propagated.affine(), computed.affine());
            // the axes are about `f32::EPSILON` long
            assert!(
                propagated.matrix3.abs_diff_eq(computed.matrix3, 1.0e-12)
                    && propagated
                        .translation
                        .abs_diff_eq(computed.translation, 1.0e-5),
                "{scales:?}: {propagated:?} {computed:?}"
            );
        }
    }

    fn match_transform_propagation_systems_inner(transforms: Vec<Transform>) {
        let (propagated, computed) = propagated_and_computed(transforms);
        approx::assert_abs_diff_eq!(propagated.affine(), computed.affine());
    }

    fn propagated_and_computed(transforms: Vec<Transform>) -> (GlobalTransform, GlobalTransform) {
        let mut app = App::new();
        app.add_plugins(TransformPlugin);

        let mut entity = None;

        for transform in transforms {
            let mut e = app.world_mut().spawn(transform);

            if let Some(parent) = entity {
                e.insert(ChildOf(parent));
            }

            entity = Some(e.id());
        }

        let leaf_entity = entity.unwrap();

        app.update();

        let transform = *app.world().get::<GlobalTransform>(leaf_entity).unwrap();

        let mut state = SystemState::<TransformHelper>::new(app.world_mut());
        let helper = state.get(app.world());

        (
            transform,
            helper.compute_global_transform(leaf_entity).unwrap(),
        )
    }
}
