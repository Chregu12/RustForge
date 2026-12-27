//! Rust equality has no implicit string-to-number conversion. Retain the
//! explicit strict spellings when translating a query that relies on this.
use crate::{Collection, KeyedCollection};
use std::{
    any::{type_name, Any, TypeId},
    fmt,
    ops::Deref,
};

impl<T> Collection<T> {
    /// Collect a vector, a collection, or an iterator into its owned elements.
    pub fn unwrap(items: impl IntoIterator<Item = T>) -> Vec<T> {
        items.into_iter().collect()
    }

    /// Clone the values for a caller that needs a mutable array. To transfer
    /// ownership with no copying use `to_vec`.
    pub fn to_array(&self) -> Vec<T>
    where
        T: Clone,
    {
        self.items.clone()
    }

    pub fn average(self) -> Option<f64>
    where
        T: Into<f64> + Copy,
    {
        self.avg()
    }

    pub fn unless_empty(self, f: impl FnOnce(Self) -> Self) -> Self {
        self.when_not_empty(f)
    }

    pub fn unless_not_empty(self, f: impl FnOnce(Self) -> Self) -> Self {
        self.when_empty(f)
    }

    pub fn r#where<K: PartialEq>(self, field: impl FnMut(&T) -> K, value: K) -> Self {
        self.where_eq(field, value)
    }

    pub fn where_strict<K: PartialEq>(self, field: impl FnMut(&T) -> K, value: K) -> Self {
        self.where_eq(field, value)
    }

    pub fn where_in_strict<K: PartialEq>(self, field: impl FnMut(&T) -> K, values: &[K]) -> Self {
        self.where_in(field, values)
    }

    pub fn where_not_in_strict<K: PartialEq>(
        self,
        field: impl FnMut(&T) -> K,
        values: &[K],
    ) -> Self {
        self.where_not_in(field, values)
    }
}

impl<T: PartialEq> Collection<T> {
    pub fn contains_strict(&self, value: &T) -> bool {
        self.contains(value)
    }

    pub fn doesnt_contain_strict(&self, value: &T) -> bool {
        self.doesnt_contain(value)
    }

    pub fn unique_strict(self) -> Self {
        self.unique()
    }

    pub fn duplicates_strict(self) -> KeyedCollection<usize, T> {
        self.duplicates()
    }
}

/// First heterogeneous item whose type differs. The error never includes
/// the value, which may contain private application data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnexpectedType {
    pub index: usize,
    pub expected: &'static str,
}

impl fmt::Display for UnexpectedType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expected {} at index {}", self.expected, self.index)
    }
}

impl std::error::Error for UnexpectedType {}

impl<T: Deref> Collection<T>
where
    T::Target: Any,
{
    /// Check the concrete type behind each pointer, including `Box<dyn Any>`
    /// or `Arc<dyn Any + Send + Sync>`. An empty collection passes.
    pub fn ensure<U: Any>(self) -> Result<Self, UnexpectedType> {
        if let Some(index) = self
            .items
            .iter()
            .position(|item| item.deref().type_id() != TypeId::of::<U>())
        {
            Err(UnexpectedType {
                index,
                expected: type_name::<U>(),
            })
        } else {
            Ok(self)
        }
    }

    /// Select matching concrete objects while retaining the original pointers.
    pub fn where_instance_of<U: Any>(self) -> Self {
        self.filter(|item| item.deref().type_id() == TypeId::of::<U>())
    }
}
