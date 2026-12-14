use std::{future::Future, sync::Arc};

use rf_macros::{auto_await, controller, controller_block, validate};
use rf_request::{with_request_context, RequestContext};
use serde_json::{json, Value};

struct Model;
struct Query(u32);

impl Model {
    async fn find(id: u32) -> Option<u32> {
        Some(id)
    }

    async fn find_typed(id: u32) -> Option<u32> {
        Some(id)
    }

    async fn all_typed() -> Vec<u32> {
        vec![2]
    }

    async fn create(attributes: Value) -> Value {
        attributes
    }

    async fn update_by_id(_id: u32, attributes: Value) -> Value {
        attributes
    }

    async fn destroy(id: u32) -> u32 {
        id
    }

    fn r#where(id: u32) -> Query {
        Query(id)
    }
}

impl Query {
    fn r#where(self, id: u32) -> Self {
        Self(self.0 + id)
    }

    async fn get(self) -> u32 {
        self.0
    }

    async fn sole(self) -> u32 {
        self.0
    }
}

#[auto_await]
async fn mixed<T>(id: T) -> Option<u32>
where
    T: Into<u32> + Send,
{
    let found = (Model::find(Model::find(id.into())?)).await?;
    let explicit_method = Query(Model::find(found)?).get().await;
    let implicit_method = Model::r#where(explicit_method).r#where(1).sole();
    Some(implicit_method)
}

#[auto_await]
fn sync_scopes() -> impl Future<Output = u32> {
    const fn value() -> u32 {
        4
    }

    const FIRST: u32 = value();
    let second = const { value() };
    let third = [3]
        .iter()
        .map(|values| [*values].first().copied().unwrap())
        .next()
        .unwrap();

    async move { Model::find(FIRST + second + third).unwrap() }
}

struct Controller;

#[controller]
impl Controller {
    pub const fn constant() -> u32 {
        1
    }

    pub fn show<T>(id: T) -> Option<u32>
    where
        T: Into<u32> + Send,
    {
        let Some(id) = Model::find(id.into()).await else {
            return Model::find(0);
        };
        Model::find(id + Self::constant())
    }
}

#[auto_await]
impl Model {
    fn explicit_only(id: u32) -> Option<u32> {
        Model::find(id).await
    }

    fn implicit_only(id: u32) -> Option<u32> {
        Model::find(id)
    }
}

controller_block! {
    BlockController {
        show() -> Option<u32> {
            let id = Model::where(2).where(Model::find(1).await?).get();
            Model::find(id)
        }
    }
}

#[tokio::test]
async fn mixed_await_retains_explicit_awaits_and_produces_send_handlers() {
    assert_eq!(tokio::spawn(mixed(3_u32)).await.unwrap(), Some(4));
    assert_eq!(
        tokio::spawn(Controller::show(3_u32)).await.unwrap(),
        Some(4)
    );
    assert_eq!(
        tokio::spawn(BlockController::show()).await.unwrap(),
        Some(3)
    );
    assert_eq!(Model::explicit_only(2).await, Some(2));
    assert_eq!(Model::implicit_only(2).await, Some(2));
    assert_eq!(sync_scopes().await, 11);
}

#[auto_await]
mod nested {
    use super::*;

    pub mod child {
        use super::*;

        pub struct Controller;

        async fn fetch_id() -> u32 {
            3
        }

        #[controller]
        impl Controller {
            pub fn show() -> Option<u32> {
                Model::find(Model::find_typed(2)?)
            }

            #[auto_await(fetch_id)]
            pub fn overridden() -> Option<u32> {
                Model::find(fetch_id())
            }
        }

        impl Controller {
            #[rf_macros::auto_await(fetch_id)]
            pub fn custom() -> Option<u32> {
                Model::find(fetch_id())
            }

            pub fn typed() -> Option<u32> {
                let id = *Model::all_typed().first()?;
                Model::find_typed(id)
            }
        }

        #[auto_await(fetch_id)]
        pub fn explicitly_annotated() -> Option<u32> {
            Model::find(fetch_id())
        }
    }
}

#[tokio::test]
async fn nested_transformations_respect_explicit_attributes() {
    use nested::child::{explicitly_annotated, Controller};

    assert_eq!(Controller::show().await, Some(2));
    assert_eq!(Controller::typed().await, Some(2));
    assert_eq!(Controller::custom().await, Some(3));
    assert_eq!(Controller::overridden().await, Some(3));
    assert_eq!(explicitly_annotated().await, Some(3));
}

#[auto_await]
fn from_crud_macros() -> (Option<u32>, Value, Value, u32) {
    let found = rf_macros::find!(Model, 1);
    let created = rf_macros::create!(Model, name = "created");
    let updated = rf_macros::update!(Model, 1, name = "updated");
    let deleted = rf_macros::delete!(Model, 1);
    (found, created, updated, deleted)
}

#[auto_await]
fn from_validation_macro() -> Result<rf_validation::ValidatedData, rf_validation::ValidationErrors>
{
    validate! { enabled: bool, visible: boolean.optional }
}

#[tokio::test]
async fn framework_macros_make_a_plain_function_async() {
    assert_eq!(
        from_crud_macros().await,
        (
            Some(1),
            json!({"name": "created"}),
            json!({"name": "updated"}),
            1
        )
    );

    let valid = Arc::new(RequestContext {
        fields: [("enabled".to_owned(), json!(false))].into(),
        ..RequestContext::default()
    });
    let data = with_request_context(valid, from_validation_macro())
        .await
        .unwrap();
    assert_eq!(data.get_bool("enabled"), Some(false));

    let invalid = Arc::new(RequestContext {
        fields: [
            ("enabled".to_owned(), json!("invalid")),
            ("visible".to_owned(), json!([])),
        ]
        .into(),
        ..RequestContext::default()
    });
    let errors = with_request_context(invalid, from_validation_macro())
        .await
        .err()
        .unwrap();
    assert!(errors.errors.contains_key("enabled"));
    assert!(errors.errors.contains_key("visible"));
}

#[auto_await]
fn cached_lookup(index: usize) -> Option<u32> {
    let mut cache = Vec::new();
    cache.push(Model::find(7)?);
    let cached = cache.get(index).copied()?;
    let found = Model::find(cached).await?;
    Some(found + Query(1).get())
}

#[tokio::test]
async fn sync_and_async_calls_in_one_handler_stay_send() {
    assert_eq!(tokio::spawn(cached_lookup(0)).await.unwrap(), Some(8));
    assert_eq!(cached_lookup(1).await, None);
}
