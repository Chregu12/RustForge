// Authentication Demo - Complete Auth Example with rf-auth
//
// Demonstrates:
// - Password hashing with bcrypt
// - JWT token generation and validation
// - User registration and login flows
// - Protected routes with authentication
// - Role-based access control
// - Token refresh mechanism

use axum::{
    extract::Extension,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json},
    routing::{get, post},
    Router,
};
use rf_auth::{middleware::require_role, Claims, JwtManager, PasswordHasher};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::RwLock;
use tracing::{info, Level};
use tracing_subscriber::FmtSubscriber;

// Simple in-memory user store (in production, use a database)
#[derive(Clone)]
struct User {
    id: i32,
    email: String,
    name: String,
    password_hash: String,
    roles: Vec<String>,
}

struct DemoUsers {
    accounts: HashMap<i32, User>,
    next_id: i32,
}

impl DemoUsers {
    fn demo(hasher: &PasswordHasher) -> rf_auth::AuthResult<Self> {
        let owner = User {
            id: 1,
            email: "user@example.com".into(),
            name: "John Doe".into(),
            password_hash: hasher.hash("SecurePass123")?,
            roles: vec!["user".into(), "admin".into()],
        };
        Ok(Self {
            accounts: [(owner.id, owner)].into(),
            next_id: 2,
        })
    }
}

type UserStore = Arc<RwLock<DemoUsers>>;

// Request/Response DTOs
#[derive(Deserialize)]
struct RegisterRequest {
    email: String,
    password: String,
    name: String,
}

#[derive(Deserialize)]
struct LoginRequest {
    email: String,
    password: String,
}

#[derive(Serialize)]
struct LoginResponse {
    token: String,
    refresh_token: String,
    expires_in: i64,
    user: UserResponse,
}

#[derive(Debug, Serialize)]
struct UserResponse {
    id: i32,
    email: String,
    name: String,
    roles: Vec<String>,
}

impl From<User> for UserResponse {
    fn from(user: User) -> Self {
        Self {
            id: user.id,
            email: user.email,
            name: user.name,
            roles: user.roles,
        }
    }
}

#[derive(Deserialize)]
struct RefreshRequest {
    refresh_token: String,
}

#[derive(Serialize)]
struct RefreshResponse {
    token: String,
    expires_in: i64,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Initialize logging
    let subscriber = FmtSubscriber::builder()
        .with_max_level(Level::INFO)
        .finish();
    tracing::subscriber::set_global_default(subscriber)?;

    info!("🚀 Authentication Demo - rf-auth with Axum");
    info!("==========================================\n");

    // Setup authentication components
    info!("🔧 Setting up authentication...");
    let password_hasher = Arc::new(PasswordHasher::bcrypt(12)?);
    let jwt_manager = Arc::new(JwtManager::new("demo-secret-key-min-32-characters-long")?);
    info!("✅ Authentication configured\n");

    // Build application router
    info!("🌐 Building application routes...");

    let users = Arc::new(RwLock::new(DemoUsers::demo(&password_hasher)?));
    let app = auth_router(password_hasher, jwt_manager, users);

    info!("✅ Routes configured\n");

    // Demo server info
    info!("📡 Server Configuration:");
    info!("   Address: http://localhost:3000");
    info!("   Endpoints:");
    info!("     GET  /            - Root endpoint");
    info!("     GET  /health      - Health check");
    info!("     POST /register    - User registration");
    info!("     POST /login       - User login");
    info!("     POST /refresh     - Refresh access token");
    info!("     GET  /profile     - User profile (protected)");
    info!("     GET  /admin       - Admin dashboard (protected, admin role required)");
    info!("Use a unique development password for /register and /login.");
    info!("Send the login token as a bearer token for /profile.");

    // Start server
    info!("🚀 Starting server on http://localhost:3000...\n");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000")
        .await
        .unwrap();

    axum::serve(listener, app).await.unwrap();

    Ok(())
}

fn auth_router(
    password_hasher: Arc<PasswordHasher>,
    jwt_manager: Arc<JwtManager>,
    users: UserStore,
) -> Router {
    Router::new()
        // Public routes
        .route("/", get(root_handler))
        .route("/health", get(health_handler))
        .route("/register", post(register_handler))
        .route("/login", post(login_handler))
        .route("/refresh", post(refresh_handler))
        // Protected routes (manually check auth in handlers)
        .route("/profile", get(profile_handler))
        .route("/admin", get(admin_handler))
        // Shared state for all routes
        .layer(Extension(password_hasher))
        .layer(Extension(jwt_manager))
        .layer(Extension(users))
}

// === Handlers ===

async fn root_handler() -> &'static str {
    "🔐 Authentication Demo API\n\nEndpoints:\n  GET  /health - Health check\n  POST /register - Register new user\n  POST /login - Login\n  POST /refresh - Refresh token\n  GET  /profile - User profile (requires auth)\n  GET  /admin - Admin dashboard (requires auth + admin role)\n"
}

async fn health_handler() -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "healthy",
        "service": "auth-demo",
    }))
}

async fn register_handler(
    Extension(hasher): Extension<Arc<PasswordHasher>>,
    Extension(users): Extension<UserStore>,
    Json(req): Json<RegisterRequest>,
) -> Result<Json<UserResponse>, (StatusCode, String)> {
    info!("📝 Registration request for: {}", req.email);

    // Validate password strength
    if !(8..=72).contains(&req.password.len()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "Password must contain 8 to 72 bytes".to_string(),
        ));
    }

    // Hash password
    let password_hash = hasher
        .hash(&req.password)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut users = users.write().await;
    if users.accounts.values().any(|user| user.email == req.email) {
        return Err((StatusCode::CONFLICT, "Email already in use".into()));
    }
    let id = users.next_id;
    users.next_id = id.checked_add(1).ok_or((
        StatusCode::SERVICE_UNAVAILABLE,
        "Account limit reached".into(),
    ))?;
    let user = User {
        id,
        email: req.email.clone(),
        name: req.name,
        password_hash,
        roles: vec!["user".to_string()],
    };

    users.accounts.insert(id, user.clone());
    info!("✅ User registered: {}", user.email);

    Ok(Json(UserResponse::from(user)))
}

async fn login_handler(
    Extension(hasher): Extension<Arc<PasswordHasher>>,
    Extension(jwt): Extension<Arc<JwtManager>>,
    Extension(users): Extension<UserStore>,
    Json(req): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, (StatusCode, String)> {
    info!("🔑 Login attempt for: {}", req.email);

    let user = users
        .read()
        .await
        .accounts
        .values()
        .find(|user| user.email == req.email)
        .cloned()
        .ok_or((StatusCode::UNAUTHORIZED, "Invalid credentials".into()))?;

    // Verify password
    let is_valid = hasher
        .verify_timing_safe(&req.password, &user.password_hash)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if !is_valid {
        info!("❌ Login failed: invalid password");
        return Err((StatusCode::UNAUTHORIZED, "Invalid credentials".to_string()));
    }

    // Generate JWT tokens
    let claims = Claims::new(user.id, user.email.clone(), user.roles.clone(), 24);

    let token = jwt
        .generate_token(&claims)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let refresh_token = jwt
        .generate_refresh_token(&claims)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    info!("✅ Login successful for: {}", user.email);

    Ok(Json(LoginResponse {
        token,
        refresh_token,
        expires_in: 24 * 3600,
        user: UserResponse::from(user),
    }))
}

async fn refresh_handler(
    Extension(jwt): Extension<Arc<JwtManager>>,
    Extension(users): Extension<UserStore>,
    Json(req): Json<RefreshRequest>,
) -> Result<Json<RefreshResponse>, (StatusCode, String)> {
    info!("🔄 Token refresh requested");

    // Validate refresh token
    let claims = jwt
        .validate_refresh_token(&req.refresh_token)
        .map_err(|_| {
            (
                StatusCode::UNAUTHORIZED,
                "Invalid refresh token".to_string(),
            )
        })?;

    let new_claims = {
        let users = users.read().await;
        let user = users
            .accounts
            .get(&claims.user_id)
            .ok_or((StatusCode::UNAUTHORIZED, "Invalid refresh token".into()))?;
        Claims::new(user.id, user.email.clone(), user.roles.clone(), 24)
    };

    let token = jwt
        .generate_token(&new_claims)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    info!("✅ Token refreshed for user: {}", claims.user_id);

    Ok(Json(RefreshResponse {
        token,
        expires_in: 24 * 3600,
    }))
}

async fn profile_handler(
    Extension(jwt): Extension<Arc<JwtManager>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // Extract and validate JWT token
    let claims = extract_claims_from_headers(&jwt, &headers)?;

    info!("👤 Profile accessed by user: {}", claims.user_id);

    Ok(Json(serde_json::json!({
        "user_id": claims.user_id,
        "email": claims.sub,
        "roles": claims.roles,
        "message": "Welcome to your profile!",
    })))
}

async fn admin_handler(
    Extension(jwt): Extension<Arc<JwtManager>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // Extract and validate JWT token
    let claims = extract_claims_from_headers(&jwt, &headers)?;

    // Check admin role
    require_role(&claims, "admin")?;

    info!("👑 Admin dashboard accessed by user: {}", claims.user_id);

    Ok(Json(serde_json::json!({
        "message": "Welcome to the admin dashboard!",
        "user_id": claims.user_id,
        "email": claims.sub,
    })))
}

/// Helper function to extract claims from Authorization header
fn extract_claims_from_headers(
    jwt: &JwtManager,
    headers: &HeaderMap,
) -> Result<Claims, (StatusCode, String)> {
    // Get Authorization header
    let auth_header = headers
        .get("Authorization")
        .and_then(|h| h.to_str().ok())
        .ok_or((
            StatusCode::UNAUTHORIZED,
            "Missing Authorization header".to_string(),
        ))?;

    // Extract token from "Bearer <token>"
    let token = auth_header.strip_prefix("Bearer ").ok_or((
        StatusCode::UNAUTHORIZED,
        "Invalid Authorization header format".to_string(),
    ))?;

    // Validate token
    let claims = jwt.validate_token(token).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            "Invalid or expired token".to_string(),
        )
    })?;

    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::{net::SocketAddr, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    async fn request(
        address: SocketAddr,
        path: &str,
        body: Option<Value>,
        bearer: Option<&str>,
    ) -> (u16, String) {
        let method = if body.is_some() { "POST" } else { "GET" };
        let body = body.map(|body| body.to_string()).unwrap_or_default();
        let auth = bearer
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let bytes = format!(
                "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            );
            stream.write_all(bytes.as_bytes()).await.unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).await.unwrap();
            let (head, body) = reply.split_once("\r\n\r\n").unwrap();
            let status = head.lines().next().unwrap().split_ascii_whitespace()
                .nth(1).unwrap().parse().unwrap();
            (status, body.to_owned())
        }).await.unwrap()
    }

    #[tokio::test]
    async fn http_refresh_uses_current_roles_and_rejects_removed_accounts() {
        let hasher = Arc::new(PasswordHasher::bcrypt(4).unwrap());
        let jwt = Arc::new(JwtManager::new("loopback-fixture-key-for-auth-demo-only").unwrap());
        let users = Arc::new(RwLock::new(DemoUsers::demo(&hasher).unwrap()));
        let app = auth_router(hasher, jwt, users.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let registration = request(
            address,
            "/register",
            Some(json!({
                "name": "Demo account", "email":"new@example.test", "password":"new passphrase",
            })),
            None,
        )
        .await;
        assert_eq!(registration.0, 200);
        let new_login = request(
            address,
            "/login",
            Some(json!({
                "email":"new@example.test", "password":"new passphrase",
            })),
            None,
        )
        .await;
        assert_eq!(new_login.0, 200);

        let login = request(
            address,
            "/login",
            Some(json!({
                "email": "user@example.com", "password": "SecurePass123",
            })),
            None,
        )
        .await;
        assert_eq!(login.0, 200);
        let login: Value = serde_json::from_str(&login.1).unwrap();
        let access = login["token"].as_str().unwrap();
        assert_eq!(request(address, "/admin", None, Some(access)).await.0, 200);

        assert_eq!(
            request(
                address,
                "/refresh",
                Some(json!({
                    "refresh_token": access,
                })),
                None
            )
            .await
            .0,
            401
        );

        {
            let mut store = users.write().await;
            let user = store.accounts.get_mut(&1).unwrap();
            user.roles.retain(|role| role != "admin");
            user.email = "updated@example.test".into();
        }

        let refresh = json!({"refresh_token": login["refresh_token"]});
        let response = request(address, "/refresh", Some(refresh.clone()), None).await;
        assert_eq!(response.0, 200);
        let response: Value = serde_json::from_str(&response.1).unwrap();
        let access = response["token"].as_str().unwrap();
        assert_eq!(request(address, "/admin", None, Some(access)).await.0, 403);
        let profile = request(address, "/profile", None, Some(access)).await;
        assert_eq!(profile.0, 200);
        let profile: Value = serde_json::from_str(&profile.1).unwrap();
        assert_eq!(profile["email"], "updated@example.test");
        assert_eq!(profile["roles"], json!(["user"]));

        users.write().await.accounts.remove(&1);
        assert_eq!(
            request(address, "/refresh", Some(refresh), None).await.0,
            401
        );
        server.abort();
        let _ = server.await;
    }
}
