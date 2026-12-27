//! Type-directed API resources for SeaORM models.

use crate::{Collection, Resource};
use sea_orm::{EntityTrait, ModelTrait};

/// Associates a SeaORM entity with its default API resource.
///
/// Implement this on the entity in the application. Each projection receives
/// only the model data already in memory.
pub trait ResourceEntity: EntityTrait {
    type Resource: Resource;

    fn to_resource(model: Self::Model) -> Self::Resource;

    fn resource_collection(
        models: impl IntoIterator<Item = Self::Model>,
    ) -> Collection<Self::Resource> {
        Collection::transform(models, Self::to_resource)
    }
}

/// Resolve the default resource from the model's associated SeaORM entity.
pub trait ToResource: ModelTrait + Sized
where
    Self::Entity: ResourceEntity<Model = Self>,
{
    fn to_resource(self) -> <Self::Entity as ResourceEntity>::Resource {
        Self::Entity::to_resource(self)
    }
}

impl<M> ToResource for M
where
    M: ModelTrait,
    M::Entity: ResourceEntity<Model = M>,
{
}

/// Resolve the item resource and transform an owned collection of models.
pub trait ToResourceCollection: IntoIterator + Sized
where
    Self::Item: ModelTrait,
    <Self::Item as ModelTrait>::Entity: ResourceEntity<Model = Self::Item>,
{
    fn to_resource_collection(
        self,
    ) -> Collection<<<Self::Item as ModelTrait>::Entity as ResourceEntity>::Resource> {
        <Self::Item as ModelTrait>::Entity::resource_collection(self)
    }
}

impl<I> ToResourceCollection for I
where
    I: IntoIterator,
    I::Item: ModelTrait,
    <I::Item as ModelTrait>::Entity: ResourceEntity<Model = I::Item>,
{
}
