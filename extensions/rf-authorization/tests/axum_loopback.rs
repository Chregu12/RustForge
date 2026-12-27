#![cfg(feature = "axum")]

use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{from_fn, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Router,
};
#[cfg(feature = "macros")]
use rf_authorization::axum::authorize_policy_model;
use rf_authorization::{
    axum::{authorize_gate, authorize_model, Authenticated, AuthorizedModel},
    gates::Gate,
    policies::{Policy, PolicyAbility, PolicyRegistry},
    Decision,
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

const ALICE: &str = "Bearer local-alice-credential";
const COLLEAGUE: &str = "Bearer local-colleague-credential";
const SAM: &str = "Bearer local-sam-credential";
const ADMIN: &str = "Bearer local-admin-credential";

#[derive(Clone)]
struct Account {
    id: u32,
    tenant: u32,
    admin: bool,
}

#[cfg_attr(feature = "macros", rf_authorization::use_policy(DocumentPolicy))]
#[derive(Clone)]
struct Document {
    id: u32,
    tenant: u32,
    owner: u32,
    written_by: Vec<u32>,
}

#[derive(Default)]
struct Fixture {
    documents: Mutex<HashMap<u32, Document>>,
    loads: AtomicUsize,
}

impl Fixture {
    fn new() -> Arc<Self> {
        let documents = [
            Document {
                id: 11,
                tenant: 1,
                owner: 101,
                written_by: Vec::new(),
            },
            Document {
                id: 22,
                tenant: 2,
                owner: 201,
                written_by: Vec::new(),
            },
        ]
        .into_iter()
        .map(|document| (document.id, document))
        .collect();
        Arc::new(Self {
            documents: Mutex::new(documents),
            loads: AtomicUsize::new(0),
        })
    }

    fn writes(&self, id: u32) -> Vec<u32> {
        self.documents.lock().unwrap()[&id].written_by.clone()
    }
}

struct DocumentPolicy {
    updates_enabled: bool,
}

impl Policy<Document> for DocumentPolicy {
    type User = Account;

    fn before(
        &self,
        user: &Account,
        _: PolicyAbility,
        model: Option<&Document>,
    ) -> Option<Decision> {
        if model.is_some_and(|document| document.tenant != user.tenant) {
            Some(Decision::DenyAsNotFound)
        } else {
            user.admin.then_some(Decision::Allow)
        }
    }

    fn view(&self, user: Option<&Account>, model: &Document) -> bool {
        user.is_some_and(|user| user.id == model.owner)
    }

    fn update(&self, user: &Account, model: &Document) -> bool {
        self.updates_enabled && user.id == model.owner
    }
}

async fn authenticate(mut request: Request, next: Next) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    // Fixture credentials resolve only to server-defined users and roles.
    let (id, tenant, admin) = match token {
        Some(ALICE) => (101, 1, false),
        Some(COLLEAGUE) => (102, 1, false),
        Some(SAM) => (201, 2, false),
        Some(ADMIN) => (103, 1, true),
        _ => return StatusCode::UNAUTHORIZED.into_response(),
    };
    request
        .extensions_mut()
        .insert(Authenticated::new(Account { id, tenant, admin }));
    next.run(request).await
}

async fn write(
    State(fixture): State<Arc<Fixture>>,
    authorized: AuthorizedModel<Account, Document>,
) -> StatusCode {
    let target = authorized.model();
    let mut documents = fixture.documents.lock().unwrap();
    let Some(document) = documents.get_mut(&target.id) else {
        return StatusCode::NOT_FOUND;
    };
    if (document.tenant, document.owner) != (target.tenant, target.owner) {
        return StatusCode::CONFLICT;
    }
    document.written_by.push(authorized.user().id);
    StatusCode::NO_CONTENT
}

fn routes(fixture: Arc<Fixture>) -> Router {
    let mut policies = PolicyRegistry::new();
    policies.register(DocumentPolicy {
        updates_enabled: true,
    });
    let registry = Arc::new(policies);

    let loader = {
        let fixture = fixture.clone();
        move |_: Authenticated<Account>, id: u32| {
            let fixture = fixture.clone();
            async move {
                fixture.loads.fetch_add(1, Ordering::Relaxed);
                Ok(fixture.documents.lock().unwrap().get(&id).cloned())
            }
        }
    };

    let mut gate = Gate::new();
    gate.define("settings", Arc::new(|user: &Account, _| user.admin));
    let gate = Arc::new(gate);

    let site = Router::new()
        .route(
            "/settings",
            get(|| async { StatusCode::NO_CONTENT })
                .route_layer(from_fn(authorize_gate(gate.clone(), "settings"))),
        )
        .route(
            "/undefined-gate",
            get(|| async { StatusCode::NO_CONTENT })
                .route_layer(from_fn(authorize_gate(gate, "unregistered"))),
        )
        .route(
            "/documents/{id}",
            post(write).route_layer(from_fn(authorize_model(
                registry.clone(),
                PolicyAbility::Update,
                loader.clone(),
            ))),
        )
        .route(
            "/unconfigured/{id}",
            post(write).route_layer(from_fn(authorize_model(
                Arc::new(PolicyRegistry::new()),
                PolicyAbility::Update,
                loader.clone(),
            ))),
        )
        .route_layer(from_fn(authenticate));

    #[cfg(feature = "macros")]
    let without_auth_loader = loader.clone();
    #[cfg(not(feature = "macros"))]
    let without_auth_loader = loader;
    let without_authentication = Router::new()
        .route(
            "/no-auth-layer/{id}",
            post(write).route_layer(from_fn(authorize_model(
                registry,
                PolicyAbility::Update,
                without_auth_loader,
            ))),
        )
        .layer(Extension(Account {
            id: 103,
            tenant: 1,
            admin: true,
        }));

    #[cfg(feature = "macros")]
    let site = {
        let policy = Arc::new(DocumentPolicy {
            updates_enabled: true,
        });
        let declared = Router::new()
            .route(
                "/declared-documents/{id}",
                post(write).route_layer(from_fn(authorize_policy_model::<Document, _, _, _>(
                    policy.clone(),
                    PolicyAbility::Update,
                    loader.clone(),
                ))),
            )
            .route(
                "/closed-documents/{id}",
                post(write).route_layer(from_fn(authorize_policy_model::<Document, _, _, _>(
                    Arc::new(DocumentPolicy {
                        updates_enabled: false,
                    }),
                    PolicyAbility::Update,
                    loader.clone(),
                ))),
            )
            .route(
                "/invalid-model-action/{id}",
                post(write).route_layer(from_fn(authorize_policy_model::<Document, _, _, _>(
                    policy.clone(),
                    PolicyAbility::Create,
                    loader.clone(),
                ))),
            )
            .route_layer(from_fn(authenticate));
        let without_verified_principal = Router::new()
            .route(
                "/declared-without-auth/{id}",
                post(write).route_layer(from_fn(authorize_policy_model::<Document, _, _, _>(
                    policy,
                    PolicyAbility::Update,
                    loader,
                ))),
            )
            .layer(Extension(Account {
                id: 103,
                tenant: 1,
                admin: true,
            }));
        site.merge(declared).merge(without_verified_principal)
    };

    site.merge(without_authentication).with_state(fixture)
}

struct Server {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(fixture: Arc<Fixture>) -> Self {
        Self::start_router(routes(fixture)).await
    }

    async fn start_router(app: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { address, task }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn request(
    address: SocketAddr,
    method: &str,
    path: &str,
    credential: Option<&str>,
) -> StatusCode {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut connection = TcpStream::connect(address).await.unwrap();
        let body = if method == "POST" {
            r#"{"role":"admin","user_id":103,"document_id":22}"#
        } else {
            ""
        };
        let authorization = credential
            .map(|token| format!("Authorization: {token}\r\n"))
            .unwrap_or_default();
        let message = format!(
            "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{authorization}\
             X-User-Role: admin\r\nX-User-Id: 103\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        connection.write_all(message.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        connection.read_to_end(&mut response).await.unwrap();
        let text = std::str::from_utf8(&response).unwrap();
        assert!(text.starts_with("HTTP/1.1 "));
        let status = text.split_ascii_whitespace().nth(1).unwrap();
        StatusCode::from_bytes(status.as_bytes()).unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn loopback_authentication_and_policy_fail_closed_before_writes() {
    let fixture = Fixture::new();
    let server = Server::start(fixture.clone()).await;
    let address = server.address;
    for (method, path, credential, expected) in [
        ("POST", "/documents/11", None, StatusCode::UNAUTHORIZED),
        (
            "POST",
            "/documents/11",
            Some("Bearer invalid"),
            StatusCode::UNAUTHORIZED,
        ),
        ("POST", "/documents/bad-id", None, StatusCode::UNAUTHORIZED),
        (
            "POST",
            "/no-auth-layer/11",
            Some(ADMIN),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "POST",
            "/unconfigured/11",
            Some(ADMIN),
            StatusCode::FORBIDDEN,
        ),
        ("GET", "/settings", Some(ALICE), StatusCode::FORBIDDEN),
        ("GET", "/undefined-gate", Some(ADMIN), StatusCode::FORBIDDEN),
        ("GET", "/settings", Some(ADMIN), StatusCode::NO_CONTENT),
    ] {
        assert_eq!(
            request(address, method, path, credential).await,
            expected,
            "{method} {path}"
        );
    }
    assert_eq!(fixture.loads.load(Ordering::Relaxed), 0);
    for (path, credential, expected) in [
        ("/documents/11", COLLEAGUE, StatusCode::FORBIDDEN),
        ("/documents/22", ALICE, StatusCode::NOT_FOUND),
        ("/documents/22", ADMIN, StatusCode::NOT_FOUND),
        ("/documents/999", ALICE, StatusCode::NOT_FOUND),
    ] {
        assert_eq!(
            request(address, "POST", path, Some(credential)).await,
            expected,
            "{path}"
        );
    }
    assert!(fixture.writes(11).is_empty());
    assert!(fixture.writes(22).is_empty());

    assert_eq!(
        request(address, "POST", "/documents/11", Some(ALICE)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        request(address, "POST", "/documents/11", Some(ADMIN)).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(fixture.writes(11), [101, 103]);
    assert!(fixture.writes(22).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_parallel_requests_keep_identity_and_resource_bound() {
    let fixture = Fixture::new();
    let server = Server::start(fixture.clone()).await;
    let address = server.address;
    let mut requests = Vec::new();
    for _ in 0..6 {
        for (path, token, expected) in [
            ("/documents/11", ALICE, StatusCode::NO_CONTENT),
            ("/documents/22", SAM, StatusCode::NO_CONTENT),
            ("/documents/11", SAM, StatusCode::NOT_FOUND),
            ("/documents/22", ALICE, StatusCode::NOT_FOUND),
        ] {
            requests.push(tokio::spawn(async move {
                assert_eq!(
                    request(address, "POST", path, Some(token)).await,
                    expected,
                    "{path}"
                );
            }));
        }
    }
    for request in requests {
        request.await.unwrap();
    }
    assert_eq!(fixture.writes(11), [101; 6]);
    assert_eq!(fixture.writes(22), [201; 6]);
}

#[cfg(feature = "macros")]
#[tokio::test]
async fn loopback_declared_policy_uses_its_configured_instance_and_verified_model() {
    let fixture = Fixture::new();
    let server = Server::start(fixture.clone()).await;
    for (path, credential, status) in [
        ("/declared-documents/11", None, StatusCode::UNAUTHORIZED),
        (
            "/declared-without-auth/11",
            Some(ADMIN),
            StatusCode::UNAUTHORIZED,
        ),
        (
            "/invalid-model-action/11",
            Some(ADMIN),
            StatusCode::FORBIDDEN,
        ),
    ] {
        assert_eq!(
            request(server.address, "POST", path, credential).await,
            status
        );
    }
    assert_eq!(fixture.loads.load(Ordering::Relaxed), 0);

    for (path, credential, status) in [
        ("/closed-documents/11", Some(ALICE), StatusCode::FORBIDDEN),
        (
            "/declared-documents/11",
            Some(COLLEAGUE),
            StatusCode::FORBIDDEN,
        ),
        ("/declared-documents/22", Some(ADMIN), StatusCode::NOT_FOUND),
        (
            "/declared-documents/999",
            Some(ALICE),
            StatusCode::NOT_FOUND,
        ),
    ] {
        assert_eq!(
            request(server.address, "POST", path, credential).await,
            status
        );
    }
    assert_eq!(fixture.loads.load(Ordering::Relaxed), 4);
    assert!(fixture.writes(11).is_empty());
    assert!(fixture.writes(22).is_empty());

    for (path, credential) in [
        ("/declared-documents/11", ALICE),
        ("/declared-documents/22", SAM),
    ] {
        assert_eq!(
            request(server.address, "POST", path, Some(credential)).await,
            StatusCode::NO_CONTENT,
        );
    }
    assert_eq!(fixture.loads.load(Ordering::Relaxed), 6);
    assert_eq!(fixture.writes(11), [101]);
    assert_eq!(fixture.writes(22), [201]);
}

#[cfg(feature = "macros")]
mod handler_attributes {
    use super::*;
    use rf_authorization::{authorize, axum::AuthorizedGate};
    use rf_routing::RouteFacade;

    #[authorize(policy = Update, using = proof)]
    async fn protected_write(
        proof: AuthorizedModel<Account, Document>,
        State(fixture): State<Arc<Fixture>>,
    ) -> Result<impl IntoResponse, StatusCode> {
        let document = fixture
            .documents
            .lock()
            .unwrap()
            .get(&proof.model().id)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?;
        assert_eq!(document.owner, proof.model().owner);
        Ok(write(State(fixture), proof).await)
    }

    #[authorize(gate = "manage", using = proof)]
    async fn protected_gate(proof: AuthorizedGate<Account>) -> impl IntoResponse {
        proof.user().id.to_string()
    }

    fn gates() -> Arc<Gate<Account>> {
        let mut gate = Gate::new();
        gate.define("manage", Arc::new(|user: &Account, _| user.admin));
        gate.define("inspect", Arc::new(|_, _| true));
        Arc::new(gate)
    }

    #[tokio::test]
    async fn authorize_attribute_rejects_missing_mismatched_and_stale_proofs() {
        let fixture = Fixture::new();
        let gate = gates();
        let loader = {
            let fixture = fixture.clone();
            move |_: Authenticated<Account>, id: u32| {
                let fixture = fixture.clone();
                async move {
                    fixture.loads.fetch_add(1, Ordering::Relaxed);
                    Ok(fixture.documents.lock().unwrap().get(&id).cloned())
                }
            }
        };
        let policy = Arc::new(DocumentPolicy {
            updates_enabled: true,
        });
        let authorized_model = authorize_policy_model::<Document, _, _, _>(
            policy.clone(),
            PolicyAbility::Update,
            loader.clone(),
        );
        let auth_route = Router::new()
            .route(
                "/update/{id}",
                post(protected_write).route_layer(from_fn(authorized_model.clone())),
            )
            .route(
                "/view-only/{id}",
                post(protected_write).route_layer(from_fn(authorize_policy_model::<
                    Document,
                    _,
                    _,
                    _,
                >(
                    policy, PolicyAbility::View, loader
                ))),
            )
            .route(
                "/principal-changed/{id}",
                post(protected_write)
                    .route_layer(from_fn(|mut req: Request, next: Next| async move {
                        req.extensions_mut().insert(Authenticated::new(Account {
                            id: 103,
                            admin: true,
                            tenant: 1,
                        }));
                        next.run(req).await
                    }))
                    .route_layer(from_fn(authorized_model)),
            )
            .route("/no-model-proof/{id}", post(protected_write))
            .route("/no-gate-proof", get(protected_gate))
            .route(
                "/wrong-gate",
                get(protected_gate).route_layer(from_fn(authorize_gate(gate.clone(), "inspect"))),
            )
            .route(
                "/right-gate",
                get(protected_gate).route_layer(from_fn(authorize_gate(gate.clone(), "manage"))),
            )
            .route(
                "/unknown-gate",
                get(protected_gate).route_layer(from_fn(authorize_gate(gate, "unknown"))),
            )
            .route_layer(from_fn(authenticate));
        let app = auth_route
            .route("/without-identity/{id}", post(protected_write))
            .with_state(fixture.clone());
        let server = Server::start_router(app).await;

        for (method, path, token, status) in [
            (
                "POST",
                "/without-identity/11",
                Some(ALICE),
                StatusCode::UNAUTHORIZED,
            ),
            ("POST", "/update/11", None, StatusCode::UNAUTHORIZED),
            (
                "POST",
                "/no-model-proof/11",
                Some(ALICE),
                StatusCode::FORBIDDEN,
            ),
            ("POST", "/view-only/11", Some(ALICE), StatusCode::FORBIDDEN),
            (
                "POST",
                "/principal-changed/11",
                Some(ALICE),
                StatusCode::FORBIDDEN,
            ),
            ("POST", "/update/11", Some(COLLEAGUE), StatusCode::FORBIDDEN),
            ("POST", "/update/22", Some(ALICE), StatusCode::NOT_FOUND),
            ("POST", "/update/99", Some(ALICE), StatusCode::NOT_FOUND),
            ("GET", "/no-gate-proof", Some(ADMIN), StatusCode::FORBIDDEN),
            ("GET", "/wrong-gate", Some(ADMIN), StatusCode::FORBIDDEN),
            ("GET", "/unknown-gate", Some(ADMIN), StatusCode::FORBIDDEN),
            ("GET", "/right-gate", Some(ALICE), StatusCode::FORBIDDEN),
            ("GET", "/right-gate", Some(ADMIN), StatusCode::OK),
        ] {
            assert_eq!(
                request(server.address, method, path, token).await,
                status,
                "{path}"
            );
        }
        assert_eq!(fixture.loads.load(Ordering::Relaxed), 5);
        assert!(fixture.writes(11).is_empty());
        assert!(fixture.writes(22).is_empty());
        assert_eq!(
            request(server.address, "POST", "/update/11", Some(ALICE)).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(fixture.loads.load(Ordering::Relaxed), 6);
        assert_eq!(fixture.writes(11), [101]);
    }

    struct DocumentsController;

    #[rf_macros::controller(prefix = "/facade")]
    #[middleware("authenticate-jwt")]
    #[middleware("resolve-account")]
    impl DocumentsController {
        #[route(POST, "/documents/{id}")]
        #[middleware("authorize-update")]
        #[authorize(policy = Update, using = proof)]
        async fn update(
            &self,
            proof: AuthorizedModel<Account, Document>,
            Extension(fixture): Extension<Arc<Fixture>>,
        ) -> StatusCode {
            write(State(fixture), proof).await
        }

        #[route(GET, "/settings")]
        #[middleware("authorize-manage")]
        #[authorize(gate = "manage", using = proof)]
        async fn settings(proof: AuthorizedGate<Account>) -> StatusCode {
            assert!(proof.user().admin);
            StatusCode::NO_CONTENT
        }
    }

    #[tokio::test]
    async fn authorize_attribute_is_enforced_on_facade_controller_actions() {
        let fixture = Fixture::new();
        let loader = {
            let fixture = fixture.clone();
            move |_: Authenticated<Account>, id: u32| {
                let fixture = fixture.clone();
                async move {
                    fixture.loads.fetch_add(1, Ordering::Relaxed);
                    Ok(fixture.documents.lock().unwrap().get(&id).cloned())
                }
            }
        };
        let registry = RouteFacade::registry();
        use rf_auth::{require_auth_with, Claims, JwtManager};
        use rf_authorization::axum::bind_identity;

        let jwt = Arc::new(JwtManager::new("local-signing-key-only-for-loopback-fixture").unwrap());
        let claims = |id| Claims::new(id, format!("{id}@example.test"), vec!["admin".into()], 1);
        let bearer = |id| format!("Bearer {}", jwt.generate_token(&claims(id)).unwrap());
        let alice = bearer(101);
        let colleague = bearer(102);
        let admin = bearer(103);
        let revoked = bearer(104);
        let refresh = format!(
            "Bearer {}",
            jwt.generate_refresh_token(&claims(103)).unwrap()
        );

        registry.bind_middleware_layer("authenticate-jwt", from_fn(require_auth_with(jwt)));
        registry.bind_middleware_layer(
            "resolve-account",
            from_fn(bind_identity(|claims: Claims| async move {
                // Current application roles take precedence over cached roles in JWTs.
                let account = match claims.user_id {
                    101 => Account {
                        id: 101,
                        tenant: 1,
                        admin: false,
                    },
                    102 => Account {
                        id: 102,
                        tenant: 1,
                        admin: false,
                    },
                    103 => Account {
                        id: 103,
                        tenant: 1,
                        admin: true,
                    },
                    _ => return Ok(None),
                };
                Ok(Some(account))
            })),
        );
        registry.bind_middleware_layer(
            "authorize-update",
            from_fn(authorize_policy_model::<Document, _, _, _>(
                Arc::new(DocumentPolicy {
                    updates_enabled: true,
                }),
                PolicyAbility::Update,
                loader,
            )),
        );
        registry.bind_middleware_layer(
            "authorize-manage",
            from_fn(authorize_gate(gates(), "manage")),
        );
        Arc::new(DocumentsController).register_routes();
        let app = RouteFacade::router()
            .unwrap()
            .layer(Extension(fixture.clone()));
        let server = Server::start_router(app).await;

        for (method, path, token, status) in [
            (
                "POST",
                "/facade/documents/11",
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "POST",
                "/facade/documents/11",
                Some(revoked.as_str()),
                StatusCode::UNAUTHORIZED,
            ),
            (
                "GET",
                "/facade/settings",
                Some(refresh.as_str()),
                StatusCode::UNAUTHORIZED,
            ),
            (
                "POST",
                "/facade/documents/11",
                Some(colleague.as_str()),
                StatusCode::FORBIDDEN,
            ),
            (
                "POST",
                "/facade/documents/22",
                Some(alice.as_str()),
                StatusCode::NOT_FOUND,
            ),
            (
                "GET",
                "/facade/settings",
                Some(alice.as_str()),
                StatusCode::FORBIDDEN,
            ),
            (
                "GET",
                "/facade/settings",
                Some(admin.as_str()),
                StatusCode::NO_CONTENT,
            ),
        ] {
            assert_eq!(
                request(server.address, method, path, token).await,
                status,
                "{path}"
            );
        }
        assert_eq!(fixture.loads.load(Ordering::Relaxed), 2);
        assert!(fixture.writes(11).is_empty());
        assert!(fixture.writes(22).is_empty());
        assert_eq!(
            request(
                server.address,
                "POST",
                "/facade/documents/11",
                Some(alice.as_str())
            )
            .await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(fixture.loads.load(Ordering::Relaxed), 3);
        assert_eq!(fixture.writes(11), [101]);
    }
}
