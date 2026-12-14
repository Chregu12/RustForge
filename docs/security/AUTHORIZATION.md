# Authentication and authorization

Use a route guard to identify the caller, then check the operation and the
specific record. In the [reference API](../../examples/reference-app/README.md),
a signed-in user can create a post. Only its owner can update or delete it.

## Protect a route

The [route middleware test](../../crates/rf/tests/route_middleware.rs) uses
`Route::get("/me", me).middleware(require_auth_with(jwt.clone()))`, where
`jwt` is an `Arc<JwtManager>`. The test also shows nested groups and a
second, application-defined `staff` middleware that runs after authentication.

- `rf::require_auth_with` takes the manager explicitly. `rf::require_auth`
  looks for an `Arc<JwtManager>` in the request extensions. It returns 401 if
  the manager is missing.
- The [JWT guard](../../crates/rf-auth/src/middleware.rs) checks the bearer
  token before the handler extracts its body. Missing, invalid and expired
  tokens return 401. A valid token supplies `Claims` in the request extensions
  and a request scope for `Auth::check()`, `Auth::id()` and `Auth::user()`.
- Apply guards to each protected operation. Protecting `GET /me` leaves a
  separately registered `POST /me` independent. Test both methods.

The guard reads the identity and roles from the token. If access depends on
current membership, load that membership before granting access.
[JWT and authentication tests](../../crates/rf-auth/tests/auth_depth.rs)
cover token validation, role helpers and concurrent request scopes.

## Choose a check

The following types come from `rf_auth` and are also available through
`rf::services::auth`. The links include the implementation and its tests.

| Question | API |
| --- | --- |
| Does this token contain a role? | [`Claims::has_role`, `has_any_role`, `has_all_roles`](../../crates/rf-auth/src/jwt.rs) |
| May this user perform a named action? | Define an async check with [`Gate<U>::define`](../../crates/rf-auth/src/authorization/gates.rs). Call `gate.allows(&user, "admin").await` for a boolean or `gate.authorize(&user, "admin").await` for a result. An undefined gate denies access. |
| May this user change this post? | Implement [`Policy<U, R>`](../../crates/rf-auth/src/authorization/policies/mod.rs), then use [`PolicyRegistry`](../../crates/rf-auth/src/authorization/registry.rs) to register the policy and call `registry.check(&user, "update", &post).await`. |
| May this user create a post? | Use `registry.check_create::<User, Post>(&user).await`. This calls the create rule without a resource instance. |

The registry stores one policy per resource type. For existing resources,
`before` can return a decision before action dispatch. Otherwise the registry
recognizes `view`, `update`, `delete`, `restore` and `force_delete`. An unknown
action or a missing policy returns false. The separate create check skips
the resource hook.

The beta `rf-authorization` extension has its own
[roles and permissions](../../extensions/rf-authorization/src/permissions.rs).
Its `UserPermissions::from_roles` builds a permission set from supplied roles.
Applications supply that data and decide when to refresh it.

## Check the result

Test access as a guest, the owner and another signed-in user. The route
test returns 403 for a missing staff role. The reference app returns 404
for both missing and other users' posts on update and delete. Its
[HTTP checks](../../scripts/reference-app-smoke.py) exercise these ownership
rules. Choose responses deliberately and verify that denied writes leave
the record unchanged.

See the [OWASP authorization guidance](https://cheatsheetseries.owasp.org/cheatsheets/Authorization_Cheat_Sheet.html)
and the [deployment checklist](SECURITY_BEST_PRACTICES.md#security-checklist).
