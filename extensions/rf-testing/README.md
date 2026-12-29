# rf-testing - RustForge Testing Framework

Comprehensive testing utilities for RustForge applications, including factories, seeders, fake data generation, and database testing utilities.

## Features

- **Factory System** - Laravel-inspired model factories for generating test data
- **Fake Data Generator** - Comprehensive fake data generation (similar to Faker)
- **Database Seeders** - Structured database seeding with dependency management
- **Testing Utilities** - HTTP testing, assertions, and database test helpers
- **CLI Integration** - Commands for generating factories and seeders

## Quick Start

### Installation

Add to your `Cargo.toml`:

```toml
[dev-dependencies]
rf-testing = { path = "../crates/rf-testing" }
```

## Fake Data Generator

Generate realistic fake data for testing:

```rust
use rf_testing::Fake;

// Names
let name = Fake::name();                    // "John Doe"
let first_name = Fake::first_name();        // "John"
let last_name = Fake::last_name();          // "Doe"
let username = Fake::username();            // "johndoe123"

// Contact
let email = Fake::email();                  // "john@example.com"
let phone = Fake::phone();                  // "(555) 123-4567"

// Address
let address = Fake::address();              // "123 Main St, Springfield, IL 62701"
let city = Fake::city();                    // "Springfield"
let state = Fake::state();                  // "Illinois"
let zip = Fake::zip();                      // "62701"

// Internet
let url = Fake::url();                      // "https://example.com"
let ipv4 = Fake::ipv4();                    // "192.168.1.1"
let user_agent = Fake::user_agent();        // "Mozilla/5.0 ..."

// Text
let word = Fake::word();                    // "lorem"
let sentence = Fake::sentence();            // "Lorem ipsum dolor sit amet."
let paragraph = Fake::paragraph();          // "Lorem ipsum..."
let title = Fake::title();                  // "The Quick Brown Fox"
let slug = Fake::slug();                    // "the-quick-brown-fox"

// Numbers
let number = Fake::number(1, 100);          // Random number between 1 and 100
let float = Fake::float(0.0, 1.0);          // Random float between 0.0 and 1.0
let boolean = Fake::boolean();              // true or false

// Dates
let date = Fake::date();                    // Random date
let datetime = Fake::datetime();            // Random datetime
let past = Fake::past_date(30);             // Date within last 30 days
let future = Fake::future_date(30);         // Date within next 30 days

// Misc
let uuid = Fake::uuid();                    // "550e8400-e29b-41d4-a716-446655440000"
let color = Fake::color_hex();              // "#FF5733"
let company = Fake::company();              // "Acme Corp"
```

## Model Factories

Create test data with factories:

### Basic Factory

```rust
use rf_testing::{Factory, FactoryDefinition, FactoryError, Fake};
use async_trait::async_trait;

#[derive(Clone, Debug)]
struct User {
    id: i32,
    name: String,
    email: String,
    password: String,
    role: String,
    created_at: jiff::Timestamp,
}

struct UserFactory {
    model: User,
}

impl Default for UserFactory {
    fn default() -> Self {
        Self {
            model: <UserFactory as FactoryDefinition>::definition(),
        }
    }
}

impl FactoryDefinition for UserFactory {
    type Model = User;

    fn definition() -> Self::Model {
        User {
            id: 0,
            name: Fake::name(),
            email: Fake::email(),
            password: hash_password("password"),
            role: "user".to_string(),
            created_at: Fake::datetime(),
        }
    }
}

rf_testing::impl_factory!(UserFactory, User);
```

### Using Factories

```rust
// Create a single user
let user = UserFactory::new().create().await?;

// Create with custom state
let admin = UserFactory::new()
    .state(|u| u.role = "admin".to_string())
    .create()
    .await?;

// Build without persisting
let user = UserFactory::new().build();

// Create multiple users
let users = UserFactory::create_many(50).await?;

// Using builder
let users = UserFactory::count(10).create().await?;
```

### Factories with Relationships

```rust
struct PostFactory {
    model: Post,
}

impl FactoryDefinition for PostFactory {
    type Model = Post;

    fn definition() -> Self::Model {
        Post {
            id: 0,
            user_id: 0,  // Will be set via relationship
            title: Fake::title(),
            slug: Fake::slug(),
            body: Fake::paragraphs(3),
            published: true,
            views: Fake::number(0, 1000),
            created_at: Fake::datetime(),
        }
    }
}

impl PostFactory {
    pub fn for_user(mut self, user_id: i32) -> Self {
        self.model.user_id = user_id;
        self
    }
}

// Usage
let user = UserFactory::new().create().await?;
let post = PostFactory::new()
    .for_user(user.id)
    .create()
    .await?;
```

## Database Seeders

Populate your database with test data:

### Basic Seeder

```rust
use rf_testing::{Seeder, SeederError};
use async_trait::async_trait;

pub struct UserSeeder;

#[async_trait]
impl Seeder for UserSeeder {
    fn name(&self) -> &str {
        "UserSeeder"
    }

    async fn run(&self) -> Result<(), SeederError> {
        // Create admin
        UserFactory::new()
            .state(|u| {
                u.email = "admin@example.com".to_string();
                u.role = "admin".to_string();
            })
            .create()
            .await?;

        // Create regular users
        UserFactory::create_many(50).await?;

        Ok(())
    }
}
```

### Seeder with Dependencies

```rust
pub struct PostSeeder;

#[async_trait]
impl Seeder for PostSeeder {
    fn name(&self) -> &str {
        "PostSeeder"
    }

    fn dependencies(&self) -> Vec<&str> {
        vec!["UserSeeder"]  // Run UserSeeder first
    }

    async fn run(&self) -> Result<(), SeederError> {
        let users = User::all().await?;

        for user in users {
            let post_count = Fake::number(5, 10) as usize;

            PostFactory::new()
                .for_user(user.id)
                .count(post_count)
                .create()
                .await?;
        }

        Ok(())
    }
}
```

### Running Seeders

```rust
use rf_testing::{SeederRunner};

let runner = SeederRunner::new()
    .add_seeder(Box::new(UserSeeder))
    .add_seeder(Box::new(PostSeeder));

// Run all seeders (respects dependencies)
runner.run_all().await?;

// Run specific seeder
runner.run_one("UserSeeder").await?;
```

## Database testing

Enable `rf-testing/orm`. `TestDatabase` creates private in-memory SQLite
independently of `DATABASE_URL`. Supply migration and seed statements
explicitly. Each recipe runs in a transaction.

```rust
use rf_testing::{database::query, TestDatabase, TestDatabaseConfig};

# async fn example() -> Result<(), Box<dyn std::error::Error>> {
let fixture = TestDatabase::with_sql(
    TestDatabaseConfig { auto_seed: true, ..Default::default() },
    &["CREATE TABLE users (id INTEGER PRIMARY KEY)"],
    &["INSERT INTO users VALUES (1)"],
).await?;
let transaction = fixture.transaction().await?;
query::assert_has(transaction.connection(), "users", &[("id", 1.into())]).await?;
transaction.rollback().await?;
fixture.refresh().await?;
# Ok(())
# }
```

`refresh` replaces the database and reruns enabled recipes. End open
transactions before refreshing or closing the fixture. Obtain a new handle
from `connection()` after a refresh. `rollback_all` replaces the fixture with
an empty database. A `TransactionGuard` owns a real transaction and rolls
back on drop.

Use `database::with_rollback` and `database::query` for a caller-provided
SeaORM connection. This crate leaves that connection's transport to the
application. `refresh_database` and the `database::helpers` functions accept
explicit existing SQLite fixture files. The refresh function removes fixture
rows and preserves tables. Keep those files distinct from application data.

## HTTP Testing

```rust
use rf_testing::HttpTester;
use axum::{Router, routing::get, Json};
use serde_json::json;

#[tokio::test]
async fn test_api_endpoint() {
    let app = Router::new()
        .route("/user", get(get_user));

    let client = HttpTester::new(app);

    client.get("/user")
        .await
        .assert_ok()
        .assert_json(json!({
            "id": 1,
            "name": "Test User"
        }))
        .await;
}
```

## CLI Commands

Generate factories and seeders using the Forge CLI:

### Make Factory

```bash
forge make:factory UserFactory
forge make:factory PostFactory --model=Post
```

This creates a factory file in `tests/factories/user_factory.rs`:

```rust
use rf_testing::{Factory, FactoryDefinition, FactoryError, Fake};
use async_trait::async_trait;
use crate::models::User;

pub struct UserFactory {
    model: User,
}

impl Default for UserFactory {
    fn default() -> Self {
        Self {
            model: Self::definition(),
        }
    }
}

impl FactoryDefinition for UserFactory {
    type Model = User;

    fn definition() -> Self::Model {
        User {
            // Fill in your model fields with fake data
            name: Fake::name(),
            email: Fake::email(),
            // ...
        }
    }
}

rf_testing::impl_factory!(UserFactory, User);
```

### Make Seeder

```bash
forge make:seeder UserSeeder
```

This creates a seeder file in `database/seeders/user_seeder.rs`:

```rust
use rf_testing::{Seeder, SeederError};
use async_trait::async_trait;

pub struct UserSeeder;

#[async_trait]
impl Seeder for UserSeeder {
    fn name(&self) -> &str {
        "UserSeeder"
    }

    async fn run(&self) -> Result<(), SeederError> {
        // Implement your seeding logic
        Ok(())
    }
}
```

### Database Seed

```bash
# Run all seeders
forge db:seed

# Run specific seeder
forge db:seed --class=UserSeeder

# Migrate fresh and seed
forge migrate:fresh --seed
```

## Custom Assertions

```rust
use rf_testing::assertions::*;

// Option assertions
assert_some_eq(Some(42), 42);
let value = assert_some(Some(10));
assert_none::<i32>(None);

// Result assertions
assert_ok_eq(Ok::<_, String>(42), 42);
let value = assert_ok(Ok::<_, String>(10));
let err = assert_err(Err::<i32, _>("error"));

// String assertions
assert_contains("Hello, World!", "World");
assert_not_contains("Hello", "Goodbye");

// Range assertions
assert_in_range(5, 1, 10);
```

## Complete Test Example

```rust
use rf_testing::{test_with_db, Factory, Fake};

test_with_db!(test_user_post_relationship, |db| async move {
    // Create user with factory
    let user = UserFactory::new()
        .state(|u| u.email = "test@example.com".to_string())
        .create()
        .await?;

    // Create posts for user
    let posts = PostFactory::new()
        .for_user(user.id)
        .count(5)
        .create()
        .await?;

    // Assertions
    assert_eq!(posts.len(), 5);
    assert_eq!(user.email, "test@example.com");

    for post in posts {
        assert_eq!(post.user_id, user.id);
        assert!(!post.title.is_empty());
    }

    Ok(())
});
```

## API Reference

### Fake Data Generator

All methods are static methods on the `Fake` struct. See the [full list](#fake-data-generator) above.

### Factory Trait

- `definition()` - Define the default state
- `new()` - Create new factory instance
- `state(modifier)` - Modify model state
- `create()` - Create and persist model
- `build()` - Build model without persisting
- `create_many(count)` - Create multiple instances
- `count(n)` - Create factory builder

### Seeder Trait

- `name()` - Get seeder name
- `run()` - Execute seeder
- `should_run()` - Conditional execution
- `dependencies()` - Define dependency order

### SeederRunner

- `new()` - Create runner
- `add_seeder(seeder)` - Add seeder
- `run_all()` - Run all seeders
- `run_one(name)` - Run specific seeder

### TestDatabase

- `new()` creates an empty private SQLite fixture.
- `with_sql(config, migrations, seed)` registers explicit SQL recipes.
- `migrate()` and `seed()` execute their recipes explicitly.
- `refresh()` replaces the database using the enabled recipes.
- `cleanup()` closes the fixture.

## License

MIT OR Apache-2.0

## Transactional SeaORM factories

Enable `rf-testing/orm` and use `rf_testing::factory::sql::SqlFactory` to build
or persist SeaORM active models.

```rust,ignore
use rf_testing::factory::sql::SqlFactory;
use sea_orm::Set;

let comments = SqlFactory::new(|| comment::ActiveModel {
    body: Set("A test comment".into()),
    ..Default::default()
});
let posts = SqlFactory::new(|| post::ActiveModel {
    title: Set("A test post".into()),
    ..Default::default()
})
.sequence(|sequence, post| post.title = Set(format!("Post {}", sequence.index + 1)))
.has_children(comments, 2);

let saved = posts.create_many(&connection, 3).await?;
```

`make` and `make_many` generate unsaved models. Persisted factories apply
`for_existing`, `for_parent`, and `has_children` through SeaORM's typed
belongs-to metadata. The batch and its after-create callbacks share a
transaction. A callback error rolls back related records and earlier rows in
the batch.

```bash
cargo test --locked -p rf-testing --features orm --test sql_factory
```

The integration test runs on SQLite without an external fixture.

## HTTP, identity, sessions and validation

Use `TestClient` to send requests through the application's Axum router.
`acting_as` supplies the typed identity the route expects as an extension.
Use a real application login route and replay its named session cookie to
test the actual account and session guards. The in-process client sends only
the cookie you select. Use Dusk to verify browser cookie policies.

```rust
let guest = rf_testing::TestClient::new(app.clone());
let login = guest.post("/login").form(&credentials)?.send().await?;
let session = rf_testing::TestClient::new(app)
    .with_session_cookie(&login, "session")?;
session.get("/account").send().await?.assert_ok();
```

Use `assert_invalid` for selected JSON validation error keys and
`assert_redirect_to` for the exact response location.
[Laravel HTTP tests](https://laravel.com/docs/13.x/http-tests)

## Database transactions and assertions

With `orm` enabled, use an explicit SeaORM test connection and migrate it
before running tests. `database::with_rollback` gives the test a real
transaction and rolls it back on success or error. SeaORM also rolls back
when the transaction is dropped. Use `database::query::assert_has`,
`assert_missing` and `assert_count` on the transaction to observe
uncommitted changes. Query values are bound and the assertion output omits
their contents. Application code must use the supplied transaction to
participate in rollback.
[Laravel database tests](https://laravel.com/docs/13.x/database-testing)

## Console programs and scoped fakes

Pass an `rf_core::process::Process` to `console::ConsoleResult::run` to capture
bounded stdout and stderr under a deadline. Assert exit status and exact
output without placing the output or arguments in failed assertions.
`Process::with_fake` verifies exact ordered commands inside the current
async task. `fakes::time::with_test_clock` gives an async future its own clock,
including across yields.
[Laravel console tests](https://laravel.com/docs/13.x/console-tests) ·
[Laravel mocking](https://laravel.com/docs/13.x/mocking)

Use `has_attached(related_factory, pivot_factory, count)` to persist a
many-to-many fixture. The pivot entity declares one belongs-to relation to
each entity. The pivot factory fills other columns, including indexed state
such as a position. A pivot constraint failure rolls back its related
records and the owning model.

HTTP response assertions accept dotted paths with array indexes such as
`team.members.0.name`, simple bracket indexes such as `$.team.members[0].name`,
and JSON Pointer syntax for keys containing dots. Use `assert_json_path_missing`
to assert absence without treating JSON null as missing. Use `assert_json_count`
with a path, or with `None` for the root array or object.
[Laravel 13 HTTP testing assertions](https://laravel.com/docs/13.x/http-tests#available-assertions)

```sh
cargo test --locked -p rf-testing --test first_party_helpers
```


Use `ConsoleResult::run_with_input` for scripted stdin, `assert_success`
or `assert_failed` for exit status, and `assert_stdout_contains` for a
required output fragment. Console input and output are bytes. A script can
answer a predetermined sequence of prompts.

Docker fixture URLs use literal IPv4 loopback, including MinIO for S3
emulation. The Compose helper targets a local Unix socket or Windows named
pipe. PostgreSQL fixture URLs explicitly select loopback plaintext using
`sslmode=disable`. Configure normal encrypted service connections in the
application, where production TLS policies apply.
