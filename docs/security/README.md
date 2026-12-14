# Security guides

Start with how the client authenticates. A JSON API with bearer tokens and a
browser form using session cookies have different requirements. A successful
sign-in still leaves the application responsible for deciding which records
the user may read or change.

| If you are building… | Start here |
| --- | --- |
| An authenticated JSON API | [Route guards, gates and policies](AUTHORIZATION.md) and the [reference app](../../examples/reference-app/README.md) |
| Browser forms | [Session middleware](../SESSIONS.md) and [CSRF tokens and session binding](CSRF_PROTECTION.md) |
| Login through an external provider | [OAuth client setup and callback requirements](OAUTH_SETUP.md) |
| Per-client request limits | [Rate limiting and proxy configuration](RATE_LIMITING.md) |
| A deployment | [Security checklist](SECURITY_BEST_PRACTICES.md#security-checklist) and [production readiness](../PRODUCTION_READINESS.md) |

## What to verify

- The [route tests](../../crates/rf/tests/route_middleware.rs) show how to
  attach a JWT guard to one route or a group, then check a role. Each HTTP
  method has its own registration.
- The [session tests](../../crates/rf/tests/session_redirect.rs) cover
  redirect messages and separate clients. The application must also bind
  each CSRF token to the session that requested it.
- The [reference API checks](../../scripts/reference-app-smoke.py) exercise
  two users, post ownership and private uploads. The
  [startup tests](../../examples/reference-app/tests/startup.rs) cover
  required settings for that application.

See [package tiers](../TIERS.md) for the support status of individual
crates. The production review covers specific reference API builds.
Review optional extensions and your deployment separately.

Report suspected vulnerabilities through the
[private reporting process](../../SECURITY.md#reporting-a-vulnerability).
