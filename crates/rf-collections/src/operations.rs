//! Eager operations, ordered key/value pairs and explicit cardinality checks.
use crate::{Collection, LazyCollection};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    hash::Hash,
    ops::RangeInclusive,
};

/// Empty and ambiguous results are distinct to prevent accidental first-row selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CardinalityError {
    Empty,
    Multiple,
    LengthMismatch,
}
impl fmt::Display for CardinalityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "no matching item",
            Self::Multiple => "more than one matching item",
            Self::LengthMismatch => "keys and values have different lengths",
        })
    }
}
impl std::error::Error for CardinalityError {}

/// Inclusive range used by the typed query helpers.
pub type Bounds<T> = RangeInclusive<T>;

impl<T> FromIterator<T> for Collection<T> {
    fn from_iter<I: IntoIterator<Item = T>>(items: I) -> Self {
        Self::new(items.into_iter().collect())
    }
}
impl<T> IntoIterator for Collection<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter()
    }
}
impl<'a, T> IntoIterator for &'a Collection<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

impl<T> Collection<T> {
    pub fn make(items: impl IntoIterator<Item = T>) -> Self {
        items.into_iter().collect()
    }
    pub fn wrap(value: Option<T>) -> Self {
        Self::make(value)
    }
    pub fn times(n: usize, f: impl FnMut(usize) -> T) -> Self {
        (1..=n).map(f).collect()
    }
    pub fn is_not_empty(&self) -> bool {
        !self.is_empty()
    }
    pub fn contains_key(&self, index: usize) -> bool {
        index < self.count()
    }
    pub fn iter(&self) -> std::slice::Iter<'_, T> {
        self.items.iter()
    }
    pub fn lazy(self) -> LazyCollection<T, std::vec::IntoIter<T>> {
        LazyCollection::new(self.into_iter())
    }
    pub fn first_or_fail(&self) -> Result<&T, CardinalityError> {
        self.first().ok_or(CardinalityError::Empty)
    }
    pub fn first_where(&self, mut test: impl FnMut(&T) -> bool) -> Option<&T> {
        self.iter().find(|v| test(v))
    }
    pub fn sole(&self) -> Result<&T, CardinalityError> {
        match self.all() {
            [] => Err(CardinalityError::Empty),
            [one] => Ok(one),
            _ => Err(CardinalityError::Multiple),
        }
    }
    pub fn sole_where(&self, mut test: impl FnMut(&T) -> bool) -> Result<&T, CardinalityError> {
        let mut iter = self.iter().filter(|v| test(v));
        let item = iter.next().ok_or(CardinalityError::Empty)?;
        if iter.next().is_some() {
            Err(CardinalityError::Multiple)
        } else {
            Ok(item)
        }
    }
    pub fn has_sole(&self) -> bool {
        self.count() == 1
    }
    pub fn has_many(&self) -> bool {
        self.count() > 1
    }
    pub fn search(&self, test: impl FnMut(&T) -> bool) -> Option<usize> {
        self.iter().position(test)
    }
    pub fn after(&self, test: impl FnMut(&T) -> bool) -> Option<&T> {
        self.items.get(self.search(test)? + 1)
    }
    pub fn before(&self, test: impl FnMut(&T) -> bool) -> Option<&T> {
        self.items.get(self.search(test)?.checked_sub(1)?)
    }
    pub fn every(&self, test: impl FnMut(&T) -> bool) -> bool {
        self.iter().all(test)
    }
    pub fn some(&self, test: impl FnMut(&T) -> bool) -> bool {
        self.iter().any(test)
    }
    pub fn percentage(&self, mut test: impl FnMut(&T) -> bool, precision: u8) -> Option<f64> {
        if self.is_empty() {
            return None;
        }
        let factor = 10f64.powi(precision.min(12).into());
        let matching = self.iter().filter(|v| test(v)).count() as f64;
        Some((100.0 * matching * factor / self.count() as f64).round() / factor)
    }
    pub fn try_map<U, E>(self, f: impl FnMut(T) -> Result<U, E>) -> Result<Collection<U>, E> {
        self.into_iter().map(f).collect()
    }
    pub fn map_into<U: From<T>>(self) -> Collection<U> {
        self.map(U::from)
    }
    pub fn flat_map<U, I: IntoIterator<Item = U>>(self, f: impl FnMut(T) -> I) -> Collection<U> {
        self.into_iter().flat_map(f).collect()
    }
    pub fn transform(&mut self, mut f: impl FnMut(&mut T)) -> &mut Self {
        for item in &mut self.items {
            f(item);
        }
        self
    }
    pub fn reduce_into<A>(self, mut accumulator: A, mut f: impl FnMut(&mut A, T)) -> A {
        for item in self {
            f(&mut accumulator, item);
        }
        accumulator
    }
    pub fn reduce_spread<A, B>(
        self,
        initial: (A, B),
        mut f: impl FnMut(A, B, T) -> (A, B),
    ) -> (A, B) {
        self.into_iter().fold(initial, |(a, b), item| f(a, b, item))
    }
    pub fn concat(mut self, other: impl IntoIterator<Item = T>) -> Self {
        self.items.extend(other);
        self
    }
    pub fn pipe_into<U: From<Self>>(self) -> U {
        self.into()
    }
    pub fn pipe_through<F: FnMut(Self) -> Self>(self, pipes: impl IntoIterator<Item = F>) -> Self {
        pipes.into_iter().fold(self, |items, mut pipe| pipe(items))
    }
    pub fn when_empty(self, f: impl FnOnce(Self) -> Self) -> Self {
        if self.is_empty() {
            f(self)
        } else {
            self
        }
    }
    pub fn when_not_empty(self, f: impl FnOnce(Self) -> Self) -> Self {
        if self.is_empty() {
            self
        } else {
            f(self)
        }
    }
    pub fn where_between<K: PartialOrd>(
        self,
        mut field: impl FnMut(&T) -> K,
        bounds: Bounds<K>,
    ) -> Self {
        self.filter(|item| bounds.contains(&field(item)))
    }
    pub fn where_not_between<K: PartialOrd>(
        self,
        mut field: impl FnMut(&T) -> K,
        bounds: Bounds<K>,
    ) -> Self {
        self.reject(|item| bounds.contains(&field(item)))
    }
    pub fn where_not_in<K: PartialEq>(
        self,
        mut field: impl FnMut(&T) -> K,
        excluded: &[K],
    ) -> Self {
        self.reject(|item| excluded.contains(&field(item)))
    }
    pub fn where_null<K>(self, mut field: impl FnMut(&T) -> Option<K>) -> Self {
        self.filter(|item| field(item).is_none())
    }
    pub fn where_not_null<K>(self, mut field: impl FnMut(&T) -> Option<K>) -> Self {
        self.filter(|item| field(item).is_some())
    }
    pub fn sort_by_desc<K: Ord>(self, mut field: impl FnMut(&T) -> K) -> Self {
        self.sort_by(|item| std::cmp::Reverse(field(item)))
    }
    /// Preserve order and start a new group whenever the predicate is false.
    pub fn chunk_while(self, mut same: impl FnMut(&T, &[T]) -> bool) -> Collection<Self> {
        let mut groups = Vec::new();
        let mut group = Vec::new();
        for item in self {
            if !group.is_empty() && !same(&item, &group) {
                groups.push(Self::new(std::mem::take(&mut group)));
            }
            group.push(item);
        }
        if !group.is_empty() {
            groups.push(Self::new(group));
        }
        Collection::new(groups)
    }
    pub fn chunk_by<K: PartialEq>(self, mut key: impl FnMut(&T) -> K) -> Collection<Self> {
        let mut previous = None;
        self.chunk_while(|item, group| {
            if previous.is_none() {
                previous = Some(key(&group[0]));
            }
            let next = key(item);
            let equal = previous.as_ref() == Some(&next);
            previous = Some(next);
            equal
        })
    }
    /// Split into at most `groups`, full groups first.
    pub fn split_in(self, groups: usize) -> Vec<Self> {
        if groups == 0 || self.is_empty() {
            return Vec::new();
        }
        let size = self.count().div_ceil(groups);
        let mut items = self.into_iter();
        std::iter::from_fn(move || {
            let chunk: Self = items.by_ref().take(size).collect();
            chunk.is_not_empty().then_some(chunk)
        })
        .collect()
    }
    pub fn stride(self, step: std::num::NonZeroUsize, offset: usize) -> Self {
        self.into_iter().skip(offset).step_by(step.get()).collect()
    }
    pub fn forget(self, indices: &[usize]) -> Self {
        self.except(indices)
    }
    pub fn pull(&mut self, index: usize) -> Option<T> {
        (index < self.count()).then(|| self.items.remove(index))
    }
    pub fn put(&mut self, index: usize, value: T) -> Result<&mut Self, T> {
        if index > self.count() {
            return Err(value);
        }
        if index == self.count() {
            self.items.push(value);
        } else {
            self.items[index] = value;
        }
        Ok(self)
    }
    pub fn unique_by<K: Eq + Hash>(self, mut key: impl FnMut(&T) -> K) -> Self {
        let mut seen = HashSet::new();
        self.filter(|v| seen.insert(key(v)))
    }
    pub fn duplicates_by<K: Eq + Hash>(
        self,
        mut key: impl FnMut(&T) -> K,
    ) -> KeyedCollection<usize, T> {
        let mut seen = HashSet::new();
        self.into_iter()
            .enumerate()
            .filter(|(_, item)| !seen.insert(key(item)))
            .collect()
    }
    pub fn intersect_using(self, other: &[T], mut equals: impl FnMut(&T, &T) -> bool) -> Self {
        self.filter(|item| other.iter().any(|right| equals(item, right)))
    }
    pub fn diff_using(self, other: &[T], mut equals: impl FnMut(&T, &T) -> bool) -> Self {
        self.reject(|item| other.iter().any(|right| equals(item, right)))
    }
}

impl<A, B> Collection<(A, B)> {
    pub fn map_spread<U>(self, mut f: impl FnMut(A, B) -> U) -> Collection<U> {
        self.map(|(a, b)| f(a, b))
    }
    pub fn each_spread(&self, mut f: impl FnMut(&A, &B)) {
        for (a, b) in self {
            f(a, b);
        }
    }
}
impl<T: PartialEq> Collection<T> {
    pub fn doesnt_contain(&self, item: &T) -> bool {
        !self.contains(item)
    }
    pub fn diff(self, other: &[T]) -> Self {
        self.diff_using(other, PartialEq::eq)
    }
    pub fn intersect(self, other: &[T]) -> Self {
        self.intersect_using(other, PartialEq::eq)
    }
    pub fn duplicates(self) -> KeyedCollection<usize, T> {
        let mut seen = Vec::new();
        self.into_iter()
            .enumerate()
            .filter_map(|(index, value)| {
                if seen.contains(&value) {
                    Some((index, value))
                } else {
                    seen.push(value);
                    None
                }
            })
            .collect()
    }
}
impl<T: Clone> Collection<T> {
    pub fn multiply(self, copies: usize) -> Self {
        if self.is_empty() {
            return self;
        }
        (0..copies).flat_map(|_| self.iter().cloned()).collect()
    }
    pub fn cross_join<U: Clone>(&self, other: &[U]) -> Collection<(T, U)> {
        self.iter()
            .flat_map(|left| other.iter().map(move |right| (left.clone(), right.clone())))
            .collect()
    }
}
impl Collection<i64> {
    pub fn range(start: i64, end: i64) -> Self {
        if start <= end {
            (start..=end).collect()
        } else {
            (end..=start).rev().collect()
        }
    }
}
impl<T: Ord> Collection<T> {
    pub fn sort_desc(mut self) -> Self {
        self.items.sort_by(|a, b| b.cmp(a));
        self
    }
    pub fn combine<V>(
        self,
        values: impl IntoIterator<Item = V>,
    ) -> Result<KeyedCollection<T, V>, CardinalityError> {
        let values: Vec<_> = values.into_iter().collect();
        if self.count() != values.len() {
            return Err(CardinalityError::LengthMismatch);
        }
        Ok(self.into_iter().zip(values).collect())
    }
}
impl<T: Serialize> Collection<T> {
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }
    pub fn to_pretty_json(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }
}
impl<T: DeserializeOwned> Collection<T> {
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json)
    }
}

/// Typed associative data. Keys are deterministic and absent values stay
/// distinct from present `Option::None` entries.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct KeyedCollection<K: Ord, V>(BTreeMap<K, V>);
impl<K: Ord, V> FromIterator<(K, V)> for KeyedCollection<K, V> {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self(iter.into_iter().collect())
    }
}
impl<K: Ord, V> IntoIterator for KeyedCollection<K, V> {
    type Item = (K, V);
    type IntoIter = std::collections::btree_map::IntoIter<K, V>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
impl<K: Ord, V> KeyedCollection<K, V> {
    pub fn new(items: impl IntoIterator<Item = (K, V)>) -> Self {
        items.into_iter().collect()
    }
    pub fn all(&self) -> &BTreeMap<K, V> {
        &self.0
    }
    pub fn keys(self) -> Collection<K> {
        self.0.into_keys().collect()
    }
    pub fn values(self) -> Collection<V> {
        self.0.into_values().collect()
    }
    pub fn get(&self, key: &K) -> Option<&V> {
        self.0.get(key)
    }
    pub fn has(&self, keys: &[K]) -> bool {
        !keys.is_empty() && keys.iter().all(|k| self.0.contains_key(k))
    }
    pub fn has_any(&self, keys: &[K]) -> bool {
        keys.iter().any(|k| self.0.contains_key(k))
    }
    pub fn put(&mut self, key: K, value: V) -> Option<V> {
        self.0.insert(key, value)
    }
    pub fn pull(&mut self, key: &K) -> Option<V> {
        self.0.remove(key)
    }
    pub fn forget(mut self, keys: &[K]) -> Self {
        for key in keys {
            self.0.remove(key);
        }
        self
    }
    pub fn only(mut self, keys: &[K]) -> Self {
        self.0.retain(|key, _| keys.contains(key));
        self
    }
    pub fn replace(mut self, other: Self) -> Self {
        self.0.extend(other);
        self
    }
    pub fn union(mut self, other: Self) -> Self {
        for (k, v) in other {
            self.0.entry(k).or_insert(v);
        }
        self
    }
    pub fn diff_keys(mut self, other: &Self) -> Self {
        self.0.retain(|k, _| !other.0.contains_key(k));
        self
    }
    pub fn intersect_by_keys(mut self, other: &Self) -> Self {
        self.0.retain(|k, _| other.0.contains_key(k));
        self
    }
    pub fn intersect_assoc_using(
        mut self,
        other: &Self,
        mut compare: impl FnMut(&V, &V) -> bool,
    ) -> Self {
        self.0
            .retain(|k, v| other.get(k).is_some_and(|w| compare(v, w)));
        self
    }
    pub fn diff_assoc_using(
        mut self,
        other: &Self,
        mut compare: impl FnMut(&V, &V) -> bool,
    ) -> Self {
        self.0
            .retain(|k, v| !other.get(k).is_some_and(|w| compare(v, w)));
        self
    }
    pub fn sort_keys(self) -> Collection<(K, V)> {
        self.into_iter().collect()
    }
    pub fn sort_keys_desc(self) -> Collection<(K, V)> {
        self.into_iter().rev().collect()
    }
    pub fn sort_keys_using(
        self,
        mut compare: impl FnMut(&K, &K) -> std::cmp::Ordering,
    ) -> Collection<(K, V)> {
        let mut entries = self.sort_keys();
        entries.items.sort_by(|(a, _), (b, _)| compare(a, b));
        entries
    }
    pub fn flip(self) -> KeyedCollection<V, K>
    where
        V: Ord,
    {
        self.into_iter().map(|(k, v)| (v, k)).collect()
    }
}
impl<K: Ord, V: PartialEq> KeyedCollection<K, V> {
    pub fn intersect_assoc(self, other: &Self) -> Self {
        self.intersect_assoc_using(other, PartialEq::eq)
    }
    pub fn diff_assoc(self, other: &Self) -> Self {
        self.diff_assoc_using(other, PartialEq::eq)
    }
}
