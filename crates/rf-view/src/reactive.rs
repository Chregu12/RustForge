//! Stateful server-rendered components for Axum and Folio.

use axum::{
    extract::{DefaultBodyLimit, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{Html, IntoResponse, Response},
    routing::get,
    Extension, Json, Router,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    marker::PhantomData,
    sync::Arc,
};
use tokio::sync::Mutex;

#[cfg(any(feature = "reactive-sqlite", feature = "reactive-postgres"))]
mod sql;

pub const CLIENT_JS: &str = include_str!("reactive.mjs");

/// An authenticated session key set by application middleware. Use a stable
/// server-side identity and remove the component state on session revocation.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ReactiveSession(pub String);

/// The browser transmits actions and revision numbers. State lives on the
/// server. Actions work on a candidate copy that is committed after rendering.
pub trait ReactiveComponent: Send + Sync + 'static {
    /// Public URL parameters accepted by this component. Use distinct names
    /// for components on the same page. The default disables URL hydration.
    const QUERY_FIELDS: &'static [&'static str] = &[];

    type Model: Clone + Default + Send;
    type Action: DeserializeOwned + Send;

    fn act(
        model: &mut Self::Model,
        action: Self::Action,
    ) -> impl Future<Output = Result<(), StatusCode>> + Send;
    /// Override to send field-specific errors without committing candidate state.
    fn act_validated(
        model: &mut Self::Model,
        action: Self::Action,
    ) -> impl Future<Output = Result<(), ReactiveError>> + Send {
        async move {
            Self::act(model, action)
                .await
                .map_err(ReactiveError::Status)
        }
    }
    /// Return trusted HTML and escape displayed user data in the template.
    fn render(model: &Self::Model) -> Result<String, StatusCode>;

    /// Render a read-only projection for public URL values. Validate value
    /// semantics here. The framework does not persist this projection or run actions.
    fn render_query(
        model: &Self::Model,
        _query: &BTreeMap<String, String>,
    ) -> Result<String, StatusCode> {
        Self::render(model)
    }
}

/// An action may reject a request or return validation messages by field.
#[derive(Debug)]
pub enum ReactiveError {
    Status(StatusCode),
    Invalid(BTreeMap<String, Vec<String>>),
}

impl From<StatusCode> for ReactiveError {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl IntoResponse for ReactiveError {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status) => status.into_response(),
            Self::Invalid(errors) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({ "errors": errors })),
            )
                .into_response(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionRequest<A> {
    action: A,
    revision: u32,
}

#[derive(Serialize)]
struct Update {
    revision: u32,
    html: String,
}

struct Entry<M> {
    model: M,
    revision: u32,
}

type SessionStates<M> = HashMap<ReactiveSession, Arc<Mutex<Entry<M>>>>;

struct Store<C: ReactiveComponent> {
    sessions: Mutex<SessionStates<C::Model>>,
    max_sessions: usize,
}

/// State for one mounted component endpoint, either local or shared through SQL. Share this
/// handle with the initial page renderer and action router. Layer the action
/// router with authenticating middleware, CSRF protection and request limits.
pub struct Reactive<C: ReactiveComponent> {
    store: Arc<Store<C>>,
    #[cfg(any(feature = "reactive-sqlite", feature = "reactive-postgres"))]
    shared: Option<Arc<sql::SqlStore<C::Model>>>,
    component: PhantomData<C>,
}

impl<C: ReactiveComponent> Clone for Reactive<C> {
    fn clone(&self) -> Self {
        Self {
            store: self.store.clone(),
            #[cfg(any(feature = "reactive-sqlite", feature = "reactive-postgres"))]
            shared: self.shared.clone(),
            component: PhantomData,
        }
    }
}

impl<C: ReactiveComponent> Reactive<C> {
    pub fn new(max_sessions: usize) -> Self {
        Self {
            store: Arc::new(Store {
                sessions: Mutex::new(HashMap::new()),
                max_sessions,
            }),
            #[cfg(any(feature = "reactive-sqlite", feature = "reactive-postgres"))]
            shared: None,
            component: PhantomData,
        }
    }

    /// Create shared component state using a SQLite pool and a stable namespace.
    #[cfg(feature = "reactive-sqlite")]
    pub async fn with_sqlite(
        pool: sqlx::SqlitePool,
        namespace: impl Into<String>,
    ) -> Result<Self, StatusCode>
    where
        C::Model: Serialize + DeserializeOwned,
    {
        Self::with_sql(sql::Pool::Sqlite(pool), namespace.into()).await
    }

    /// Create shared component state using a PostgreSQL pool and a stable namespace.
    #[cfg(feature = "reactive-postgres")]
    pub async fn with_postgres(
        pool: sqlx::PgPool,
        namespace: impl Into<String>,
    ) -> Result<Self, StatusCode>
    where
        C::Model: Serialize + DeserializeOwned,
    {
        Self::with_sql(sql::Pool::Postgres(pool), namespace.into()).await
    }

    #[cfg(any(feature = "reactive-sqlite", feature = "reactive-postgres"))]
    async fn with_sql(pool: sql::Pool, namespace: String) -> Result<Self, StatusCode>
    where
        C::Model: Serialize + DeserializeOwned,
    {
        let mut component = Self::new(0);
        component.shared = Some(Arc::new(sql::SqlStore::initialize(pool, namespace).await?));
        Ok(component)
    }

    /// Mount at a fixed same-origin path. GET refreshes the current state
    /// after a revision conflict. The application owns session authentication.
    pub fn router(self, endpoint: &str) -> Router {
        Router::new()
            .route(endpoint, get(refresh::<C>).post(update::<C>))
            .route_layer(DefaultBodyLimit::max(16 * 1024))
            .with_state(self)
    }

    /// Drop the session's component state on logout or expiry.
    pub async fn forget(&self, session: &ReactiveSession) {
        if let Err(status) = self.try_forget(session).await {
            tracing::error!(%status, "Could not remove reactive component state");
        }
    }

    /// Remove component state from an authenticated session and report any
    /// backend failure. Call this when the application revokes the session.
    pub async fn try_forget(&self, session: &ReactiveSession) -> Result<(), StatusCode> {
        #[cfg(any(feature = "reactive-sqlite", feature = "reactive-postgres"))]
        if let Some(shared) = &self.shared {
            return shared.forget(session).await;
        }
        self.store.sessions.lock().await.remove(session);
        Ok(())
    }

    /// Transfer state to a newly authenticated session after rotation.
    /// Advance the revision so already-open pages have to reload state
    /// before another action. The caller owns session authentication.
    pub async fn renew(
        &self,
        current: &ReactiveSession,
        next: &ReactiveSession,
    ) -> Result<bool, StatusCode> {
        if current == next {
            return Err(StatusCode::BAD_REQUEST);
        }
        #[cfg(any(feature = "reactive-sqlite", feature = "reactive-postgres"))]
        if let Some(shared) = &self.shared {
            return shared.renew(current, next).await;
        }
        let mut sessions = self.store.sessions.lock().await;
        if sessions.contains_key(next) {
            return Err(StatusCode::CONFLICT);
        }
        let Some(held) = sessions.get(current).cloned() else {
            return Ok(false);
        };
        let mut entry = held.lock().await;
        entry.revision = entry.revision.checked_add(1).ok_or(StatusCode::CONFLICT)?;
        sessions.remove(current);
        drop(entry);
        sessions.insert(next.clone(), held);
        Ok(true)
    }

    /// Render the component's initial HTML. The endpoint must be the path
    /// mounted through [`Self::router`].
    pub async fn mount(
        &self,
        endpoint: &str,
        session: &ReactiveSession,
    ) -> Result<Html<String>, StatusCode> {
        self.mount_section(endpoint, session, None).await
    }

    /// Mount an independently updated child. Its key must be stable within its parent.
    pub async fn mount_keyed(
        &self,
        endpoint: &str,
        session: &ReactiveSession,
        key: &str,
    ) -> Result<Html<String>, StatusCode> {
        if key.is_empty() {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        self.mount_section(endpoint, session, Some(key)).await
    }

    async fn mount_section(
        &self,
        endpoint: &str,
        session: &ReactiveSession,
        key: Option<&str>,
    ) -> Result<Html<String>, StatusCode> {
        let uri = endpoint
            .parse::<http::Uri>()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if !endpoint.starts_with('/')
            || endpoint.starts_with("//")
            || endpoint.contains(['\\', '#', '"', '&', '<', '>'])
            || uri.query().is_some()
            || uri.authority().is_some()
        {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        let fields = query_fields::<C>()?;
        let Update { revision, html } = self.snapshot(session, None).await?;
        let key = key.map_or_else(String::new, |key| {
            format!(r#" data-rf-key="{}""#, tera::escape_html(key))
        });
        let public = if fields.is_empty() {
            String::new()
        } else {
            format!(r#" data-rf-query-fields="{}""#, fields.join(" "))
        };
        Ok(Html(format!(
            r#"<section data-rf-component="{endpoint}" data-rf-revision="{revision}"{key}{public}>{html}</section>"#
        )))
    }

    async fn snapshot(
        &self,
        session: &ReactiveSession,
        query: Option<&BTreeMap<String, String>>,
    ) -> Result<Update, StatusCode> {
        let render = |model| match query {
            Some(query) => C::render_query(model, query),
            None => C::render(model),
        };
        #[cfg(any(feature = "reactive-sqlite", feature = "reactive-postgres"))]
        if let Some(shared) = &self.shared {
            let current = shared.load(session).await?;
            let entry = if let Some(entry) = current {
                entry
            } else if query.is_some() {
                return Ok(Update {
                    revision: 0,
                    html: render(&C::Model::default())?,
                });
            } else {
                let model = C::Model::default();
                C::render(&model)?;
                shared.initialize_session(session, model).await?;
                shared.load(session).await?.ok_or(StatusCode::CONFLICT)?
            };
            return Ok(Update {
                revision: entry.revision,
                html: render(&entry.model)?,
            });
        }
        let entry = {
            let mut sessions = self.store.sessions.lock().await;
            if let Some(entry) = sessions.get(session) {
                entry.clone()
            } else {
                if query.is_some() {
                    return Ok(Update {
                        revision: 0,
                        html: render(&C::Model::default())?,
                    });
                }
                if sessions.len() >= self.store.max_sessions {
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                let model = C::Model::default();
                let html = C::render(&model)?;
                sessions.insert(
                    session.clone(),
                    Arc::new(Mutex::new(Entry { model, revision: 0 })),
                );
                return Ok(Update { revision: 0, html });
            }
        };
        let entry = entry.lock().await;
        Ok(Update {
            revision: entry.revision,
            html: render(&entry.model)?,
        })
    }
}

pub fn client_router(path: &str) -> Router {
    Router::new().route(
        path,
        get(|| async {
            (
                [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                CLIENT_JS,
            )
        }),
    )
}

fn private(result: Result<Update, ReactiveError>) -> Response {
    let mut response = result.map_or_else(IntoResponse::into_response, |update| {
        Json(update).into_response()
    });
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn query_fields<C: ReactiveComponent>() -> Result<&'static [&'static str], StatusCode> {
    let fields = C::QUERY_FIELDS;
    if fields.len() > 16
        || fields.iter().any(|name| {
            name.is_empty()
                || name.len() > 32
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
    {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    Ok(fields)
}

fn public_query<C: ReactiveComponent>(uri: &Uri) -> Result<BTreeMap<String, String>, StatusCode> {
    let names = query_fields::<C>()?;
    if names.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if uri.query().is_some_and(|query| query.len() > 4096) {
        return Err(StatusCode::URI_TOO_LONG);
    }
    let Query(pairs) =
        Query::<Vec<(String, String)>>::try_from_uri(uri).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut public = BTreeMap::new();
    for (name, value) in pairs {
        if names.contains(&name.as_str())
            && (value.len() > 256 || public.insert(name, value).is_some())
        {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    Ok(public)
}

async fn refresh<C: ReactiveComponent>(
    State(component): State<Reactive<C>>,
    session: Option<Extension<ReactiveSession>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let Some(Extension(session)) = session else {
        return private(Err(StatusCode::UNAUTHORIZED.into()));
    };
    let query = if headers.contains_key("x-rf-query") {
        match public_query::<C>(&uri) {
            Ok(query) => Some(query),
            Err(status) => return private(Err(status.into())),
        }
    } else {
        None
    };
    private(
        component
            .snapshot(&session, query.as_ref())
            .await
            .map_err(Into::into),
    )
}

async fn update<C: ReactiveComponent>(
    State(component): State<Reactive<C>>,
    session: Option<Extension<ReactiveSession>>,
    Json(input): Json<ActionRequest<C::Action>>,
) -> Response {
    let Some(Extension(session)) = session else {
        return private(Err(StatusCode::UNAUTHORIZED.into()));
    };
    private(component.apply(&session, input).await)
}

impl<C: ReactiveComponent> Reactive<C> {
    async fn apply(
        &self,
        session: &ReactiveSession,
        input: ActionRequest<C::Action>,
    ) -> Result<Update, ReactiveError> {
        #[cfg(any(feature = "reactive-sqlite", feature = "reactive-postgres"))]
        if let Some(shared) = &self.shared {
            let current = shared.load(session).await?.ok_or(StatusCode::CONFLICT)?;
            let expected = input.revision;
            let (next, html) = apply_to_model::<C>(&current, input).await?;
            let revision = next.revision;
            shared.save(session, expected, next).await?;
            return Ok(Update { revision, html });
        }
        let entry = self
            .store
            .sessions
            .lock()
            .await
            .get(session)
            .cloned()
            .ok_or(StatusCode::CONFLICT)?;
        let mut entry = entry.lock().await;
        let (next, html) = apply_to_model::<C>(&entry, input).await?;
        let revision = next.revision;
        *entry = next;
        Ok(Update { revision, html })
    }
}

fn apply_to_model<C: ReactiveComponent>(
    current: &Entry<C::Model>,
    input: ActionRequest<C::Action>,
) -> impl Future<Output = Result<(Entry<C::Model>, String), ReactiveError>> + Send {
    let revision = (current.revision == input.revision)
        .then(|| current.revision.checked_add(1))
        .flatten();
    let mut model = current.model.clone();
    async move {
        let revision = revision.ok_or(StatusCode::CONFLICT)?;
        C::act_validated(&mut model, input.action).await?;
        let html = C::render(&model)?;
        Ok((Entry { model, revision }, html))
    }
}
