//! Small typed helpers independent of the RF application container.
pub use cookie::Cookie;
use cookie::SameSite;
pub use fake::faker;
use fake::{Dummy, Fake};
use serde_json::Value;
use std::{
    any::{type_name, TypeId},
    collections::HashSet,
};

/// Evaluate a deferred value once. Eager Rust expressions can be used directly.
pub fn value<T>(factory: impl FnOnce() -> T) -> T {
    factory()
}

/// Build a property object from named values, retaining arrays and nulls.
pub fn literal<K: Into<String>>(properties: impl IntoIterator<Item = (K, Value)>) -> Value {
    Value::Object(properties.into_iter().map(|(k, v)| (k.into(), v)).collect())
}

/// Invoke the supplied error reporter using the same contract as `report_if`.
pub fn report<E: ?Sized>(error: &E, reporter: impl FnOnce(&E)) {
    reporter(error);
}

/// Generate fixture data using an explicit locale and provider.
/// Never use synthetic data generators for credentials or tokens.
///
/// ```rust
/// use rf_helpers::{fake, faker};
/// let name: String = fake(faker::name::en::Name());
/// assert!(!name.is_empty());
/// ```
pub fn fake<C, T: Dummy<C>>(provider: C) -> T {
    provider.fake()
}

/// A name or value that cannot be represented as a single HTTP cookie.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("Invalid cookie name or value")]
pub struct InvalidCookie;

/// A host-only, path-wide secure session cookie. Encode non-ASCII values first.
/// Delimiters and controls must never create extra cookies or attributes.
pub fn cookie(name: &str, value: &str) -> Result<Cookie<'static>, InvalidCookie> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        || !value
            .bytes()
            .all(|b| matches!(b, 0x21 | 0x23..=0x2b | 0x2d..=0x3a | 0x3c..=0x5b | 0x5d..=0x7e))
    {
        return Err(InvalidCookie);
    }
    Ok(Cookie::build((name.to_owned(), value.to_owned()))
        .path("/")
        .secure(true)
        .http_only(true)
        .same_site(SameSite::Lax)
        .build())
}

/// Explicit trait graph for models and trait objects. Rust has no runtime
/// enumeration of all implemented traits. Declare the subset to expose via
/// [`uses_traits!`](crate::uses_traits).
pub trait UsesTraits: 'static {
    fn visit_traits(graph: &mut TraitList);
}

/// Ordered, duplicate-free list used during recursive expansion.
#[doc(hidden)]
#[derive(Default)]
pub struct TraitList {
    ids: HashSet<TypeId>,
    names: Vec<&'static str>,
}

impl TraitList {
    pub fn include<T: UsesTraits + ?Sized>(&mut self) {
        if self.ids.insert(TypeId::of::<T>()) {
            let name = type_name::<T>();
            self.names.push(name.strip_prefix("dyn ").unwrap_or(name));
            T::visit_traits(self);
        }
    }
}

/// Names of declared traits and their supertraits, in depth-first order.
/// Type names are diagnostic metadata, never stable identifiers.
pub fn class_uses_recursive<T: UsesTraits + ?Sized>() -> Vec<&'static str> {
    let mut graph = TraitList::default();
    graph.ids.insert(TypeId::of::<T>());
    T::visit_traits(&mut graph);
    graph.names
}

/// Supertraits of a registered trait object, omitting the object itself.
pub fn trait_uses_recursive<T: UsesTraits + ?Sized>() -> Vec<&'static str> {
    class_uses_recursive::<T>()
}

/// Declare object-safe traits to expose. Every listed implementation is checked
/// at compile time. Declare each trait object too, including leaves.
///
/// ```rust
/// use rf_helpers::{uses_traits, trait_uses_recursive, class_uses_recursive};
/// trait Named {}
/// trait Account: Named {}
/// struct User;
/// impl Named for User {}
/// impl Account for User {}
/// uses_traits!(dyn Named => []);
/// uses_traits!(dyn Account => [Named]);
/// uses_traits!(User => [Account, Named]);
/// assert_eq!(class_uses_recursive::<User>().len(), 2);
/// assert_eq!(trait_uses_recursive::<dyn Account>().len(), 1);
/// ```
///
/// ```compile_fail
/// use rf_helpers::uses_traits;
/// trait Named {}
/// struct Anonymous;
/// uses_traits!(dyn Named => []);
/// uses_traits!(Anonymous => [Named]);
/// ```
#[macro_export]
macro_rules! uses_traits {
    ($ty:ty => [$($parent:path),* $(,)?]) => {
        impl $crate::UsesTraits for $ty {
            fn visit_traits(_graph: &mut $crate::TraitList) {
                $({
                    fn assert_impl<T: ?Sized + $parent>() {}
                    assert_impl::<Self>();
                    _graph.include::<dyn $parent>();
                })*
            }
        }
    };
}
