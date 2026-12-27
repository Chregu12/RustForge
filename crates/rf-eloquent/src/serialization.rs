//! Explicit model serialization with visibility, appended fields and loaded relationships.

use crate::{CastError, EagerLoadable, HasCasts};
use jiff::{
    fmt::strtime::{BrokenDownTime, Config, PosixCustom},
    Timestamp,
};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use thiserror::Error;

fn model_date_format(format: &str) -> String {
    let mut result = String::with_capacity(format.len());
    let mut chars = format.chars();
    while let Some(character) = chars.next() {
        if character != '%' {
            result.push(character);
            continue;
        }
        // Preserve the established RFC 3339 shorthand and escaped percent.
        match chars.next() {
            Some('+') => result.push_str("%Y-%m-%dT%H:%M:%S%.f%:z"),
            Some(spec) => {
                result.push('%');
                result.push(spec);
            }
            None => result.push('%'),
        }
    }
    result
}

type Fields = Map<String, Value>;
type Source<M> = Arc<dyn Fn(&M) -> Result<Fields, SerializationError> + Send + Sync>;
type Field<M> = Arc<dyn Fn(&M) -> Result<Option<Value>, SerializationError> + Send + Sync>;

#[derive(Debug, Error)]
pub enum SerializationError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Cast(#[from] CastError),
    #[error("The model must serialize as a JSON object")]
    NotAnObject,
    #[error("Loaded relationship '{0}' has an unexpected type or cardinality")]
    Relationship(String),
    #[error("Invalid date format")]
    DateFormat,
}

/// Serialize a model using allowlists or hidden fields, computed attributes
/// and already loaded nested relationships. This type never queries the DB.
#[derive(Clone)]
pub struct ModelSerialization<M> {
    source: Source<M>,
    visible: Option<BTreeSet<String>>,
    hidden: BTreeSet<String>,
    appends: BTreeMap<String, Field<M>>,
    relations: BTreeMap<String, Field<M>>,
}

impl<M: 'static> ModelSerialization<M> {
    /// Start from a Serde model object. Keep relationship caches out of the base
    /// model's Serde representation using `#[serde(skip)]`.
    pub fn new() -> Self
    where
        M: Serialize,
    {
        Self::from_attributes(|model| match serde_json::to_value(model)? {
            Value::Object(fields) => Ok(fields),
            _ => Err(SerializationError::NotAnObject),
        })
    }

    /// Supply base attributes explicitly, for example for a SeaORM model
    /// whose generated struct does not derive Serialize.
    pub fn from_attributes(
        source: impl Fn(&M) -> Result<Fields, SerializationError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            source: Arc::new(source),
            visible: None,
            hidden: BTreeSet::new(),
            appends: BTreeMap::new(),
            relations: BTreeMap::new(),
        }
    }

    /// Restrict this projection to the named attributes and relationships.
    pub fn only(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.visible = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Hide attributes or relationships from this projection.
    pub fn make_hidden(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.hidden.extend(names.into_iter().map(Into::into));
        self
    }

    /// Reveal explicitly named fields. Other visibility rules stay in effect.
    pub fn make_visible(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        for name in names {
            let name = name.into();
            self.hidden.remove(&name);
            if let Some(visible) = &mut self.visible {
                visible.insert(name);
            }
        }
        self
    }

    /// Add a computed field. The callback runs only when the field is visible.
    pub fn append<T: Serialize>(
        self,
        name: impl Into<String>,
        compute: impl Fn(&M) -> T + Send + Sync + 'static,
    ) -> Self {
        self.try_append(name, move |model| Ok(compute(model)))
    }

    pub fn try_append<T: Serialize>(
        mut self,
        name: impl Into<String>,
        compute: impl Fn(&M) -> Result<T, SerializationError> + Send + Sync + 'static,
    ) -> Self {
        self.appends.insert(
            name.into(),
            Arc::new(move |model| Ok(Some(serde_json::to_value(compute(model)?)?))),
        );
        self
    }

    /// Serialize a raw attribute through the model's registered RustForge cast.
    pub fn cast(
        self,
        name: &'static str,
        read: impl Fn(&M) -> Option<&str> + Send + Sync + 'static,
    ) -> Self
    where
        M: HasCasts,
    {
        self.try_append(name, move |model| {
            read(model)
                .map(|raw| model.cast_attribute(name, raw))
                .transpose()
                .map_err(Into::into)
        })
    }

    /// Apply a strftime format to a Jiff date or timestamp. A missing value
    /// becomes JSON null.
    pub fn date<D: Into<BrokenDownTime>>(
        self,
        name: impl Into<String>,
        format: impl Into<String>,
        read: impl Fn(&M) -> Option<D> + Send + Sync + 'static,
    ) -> Result<Self, SerializationError> {
        let format = model_date_format(&format.into());
        let config = Config::new().custom(PosixCustom::new());
        BrokenDownTime::from(Timestamp::UNIX_EPOCH)
            .to_string_with_config(&config, &format)
            .map_err(|_| SerializationError::DateFormat)?;
        Ok(self.try_append(name, move |model| {
            read(model)
                .map(|value| {
                    value
                        .into()
                        .to_string_with_config(&config, &format)
                        .map_err(|_| SerializationError::DateFormat)
                })
                .transpose()
        }))
    }

    /// Serialize a relationship only when the model carries a loaded value.
    /// Return `None` for an unloaded relation or `Some(Value::Null)` for a
    /// loaded to-one with no matching row.
    pub fn relationship(
        mut self,
        name: impl Into<String>,
        read: impl Fn(&M) -> Result<Option<Value>, SerializationError> + Send + Sync + 'static,
    ) -> Self {
        self.relations.insert(name.into(), Arc::new(read));
        self
    }

    /// Serialize the typed result previously attached by the eager loader.
    pub fn eager_many<R: 'static>(
        self,
        name: impl Into<String>,
        related: ModelSerialization<R>,
    ) -> Self
    where
        M: EagerLoadable,
    {
        let name = name.into();
        self.relationship(name.clone(), move |model| {
            loaded::<_, R>(model, &name)?
                .map(|rows| related.collection(rows).map(Value::Array))
                .transpose()
        })
    }

    /// Serialize a loaded to-one relation using the related model's rules.
    pub fn eager_one<R: 'static>(
        self,
        name: impl Into<String>,
        related: ModelSerialization<R>,
    ) -> Self
    where
        M: EagerLoadable,
    {
        let name = name.into();
        self.relationship(name.clone(), move |model| {
            match loaded::<_, R>(model, &name)? {
                None => Ok(None),
                Some([]) => Ok(Some(Value::Null)),
                Some([row]) => related.to_value(row).map(Some),
                Some(_) => Err(SerializationError::Relationship(name.clone())),
            }
        })
    }

    /// Serialize model attributes and appended fields without relationships.
    pub fn attributes(&self, model: &M) -> Result<Fields, SerializationError> {
        let mut attributes = (self.source)(model)?;
        attributes.retain(|name, _| self.selected(name));
        self.write_fields(model, &mut attributes, &self.appends)?;
        Ok(attributes)
    }

    pub fn to_value(&self, model: &M) -> Result<Value, SerializationError> {
        let mut attributes = self.attributes(model)?;
        self.write_fields(model, &mut attributes, &self.relations)?;
        Ok(Value::Object(attributes))
    }

    pub fn collection(&self, records: &[M]) -> Result<Vec<Value>, SerializationError> {
        records.iter().map(|model| self.to_value(model)).collect()
    }

    /// Adapt a model to any Serde consumer with this projection.
    pub fn view<'a>(&'a self, model: &'a M) -> ModelView<'a, M> {
        ModelView {
            schema: self,
            model,
        }
    }

    fn selected(&self, name: &str) -> bool {
        !self.hidden.contains(name)
            && self
                .visible
                .as_ref()
                .is_none_or(|visible| visible.contains(name))
    }

    fn write_fields(
        &self,
        model: &M,
        fields: &mut Fields,
        defined: &BTreeMap<String, Field<M>>,
    ) -> Result<(), SerializationError> {
        for (name, read) in defined {
            if self.selected(name) {
                if let Some(value) = read(model)? {
                    fields.insert(name.clone(), value);
                }
            }
        }
        Ok(())
    }
}

impl<M: Serialize + 'static> Default for ModelSerialization<M> {
    fn default() -> Self {
        Self::new()
    }
}

fn loaded<'a, M: EagerLoadable, R: 'static>(
    model: &'a M,
    name: &str,
) -> Result<Option<&'a [R]>, SerializationError> {
    model
        .get_loaded_relation(name)
        .map(|relation| {
            relation
                .downcast_ref::<Vec<R>>()
                .map(Vec::as_slice)
                .ok_or_else(|| SerializationError::Relationship(name.to_owned()))
        })
        .transpose()
}

pub struct ModelView<'a, M> {
    schema: &'a ModelSerialization<M>,
    model: &'a M,
}

impl<M: 'static> Serialize for ModelView<'_, M> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.schema
            .to_value(self.model)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}
