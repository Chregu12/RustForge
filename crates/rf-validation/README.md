# rf-validation

Validate request data with RustForge's rule-based JSON validator or derive
validation for typed input structs.

## Precognition on JSON routes

Use `precognitive_json_nested` for dotted paths such as `profile.email` and
array rules such as `team.members.*.email`. Configure the same rules in the
normal write handler with `Validator::quick_validate_nested`.

```rust
use axum::{extract::Json, http::StatusCode, middleware, routing::post, Router};
use rf_validation::{
    precognitive_json_nested, rules::{ArrayRule, EmailRule, RequiredRule},
    Rule, ValidationRejection, ValidationRules, Validator,
};
use serde_json::Value;
use std::collections::HashMap;

fn rules() -> ValidationRules {
    HashMap::from([
        ("members", vec![Box::new(RequiredRule) as Box<dyn Rule>, Box::new(ArrayRule)]),
        ("members.*.email", vec![Box::new(RequiredRule) as Box<dyn Rule>, Box::new(EmailRule)]),
    ])
}

async fn store(Json(input): Json<HashMap<String, Value>>)
    -> Result<StatusCode, ValidationRejection>
{
    let validated = Validator::quick_validate_nested(input, rules())
        .await
        .map_err(ValidationRejection::ValidationError)?;
    // Perform the write with validated.data.
    Ok(StatusCode::CREATED)
}

let router: Router = Router::new()
    .route("/members", post(store))
    .route_layer(middleware::from_fn(|request, next| {
        precognitive_json_nested(request, next, rules)
    }));
// Apply the application's authorization layer outside the preview layer.
```

Send `Precognition: true` for a validation-only request. Optionally send
`Precognition-Validate-Only: members.0.email,members.2.email` or
`Precognition-Validate-Only: members.*.email` to validate just those fields.
Validation errors use concrete paths such as `members.2.email`. Unknown,
malformed, or unresolvable selectors receive HTTP 400. A supplied selector
must resolve to at least one configured field.

Apply authentication, authorization, rate limiting, and CSRF protection
outside the Precognition layer when applicable. The preview layer consumes
the JSON and returns 204 or a validation response before the write handler.
A request without Precognition metadata continues to the normal handler,
where full validation runs before the write.

## File-related checks and field semantics

Wrap a rule in `SubmitOnlyRule(rule)` when it should run only on full
submission. For example, wrap both the required check and validation of a
server-issued upload reference. Precognition skips the wrapped rules even
if their field was selected. Use the multipart layer below on routes that
accept previews of actual uploads.
[Laravel 13 Precognition](https://laravel.com/docs/13.x/precognition#handling-file-uploads)

- The existing `precognitive_json` and `Validator::quick_validate` APIs
  continue to use literal top-level keys.
- In nested mode, each `*` in a rule expands over the existing indexes of
  one JSON array. Add rules on the array itself to require its presence and
  validate its type. A missing leaf in an existing entry is checked as null.
- The full original payload stays available to rules. Built-in rules with
  named cross-field references still use literal keys and do not substitute
  wildcard indexes in their arguments.
- Both modes retain the established strict header checks. In nested mode,
  unknown selectors are errors even when other requested fields are valid.

The targeted suite includes real local HTTP requests:

```bash
cargo test --offline -p rf-validation --test precognition_http
```

## Multipart file previews

Laravel clients omit files from previews by default and can opt in with
`form.validateFiles()`. In RustForge, install `precognitive_files` on the
multipart write route and send the selected file parts in `multipart/form-data`
with `Precognition: true` and `Precognition-Validate-Only: notes`. Other fields
may be present. Only selected files are checked. File keys are exact part names
such as `attachments.1`. Multipart previews use file rules, while JSON previews
use the existing JSON middleware.
[Laravel 13 Precognition](https://laravel.com/docs/13.x/precognition#handling-file-uploads)

```rust
use axum::{middleware, routing::post, Router};
use rf_validation::{kb, precognitive_files, rules::FileSizeRule, FilePreviewRule, FilePreviewRules};

fn check_notes(bytes: Option<&[u8]>) -> Result<(), String> {
    let bytes = bytes.ok_or_else(|| "Upload notes are required".to_owned())?;
    FileSizeRule::new().min(1).max(kb(512)).check(bytes.len())?;
    std::str::from_utf8(bytes)
        .map(|_| ())
        .map_err(|_| "Upload notes must contain UTF-8 text".to_owned())
}

fn file_rules() -> FilePreviewRules {
    [("notes", check_notes as FilePreviewRule)].into()
}

// The store handler calls check_notes with its parsed file bytes before writing.
let router: Router = Router::new().route("/uploads", post(store))
    .route_layer(middleware::from_fn(|request, next| {
        precognitive_files(request, next, file_rules)
    }));
// Apply authentication, authorization, CSRF, and rate limiting outside this layer.
```

Checks receive the actual bytes or `None` for a missing part. Keep them
read-only and use client-safe messages. A selected field submitted as text,
a duplicate selection or part, or an unknown selection receives HTTP 400.
File check failures use HTTP 422 with errors keyed by the selected part name.
Success uses HTTP 204 and `Precognition-Success: true`. Every upload and all
multipart overhead count toward the 2 MiB request ceiling and the Axum route
limit, whichever is lower. At most 64 parts are accepted. Exceeding these
limits returns HTTP 413 before file checks. Ordinary requests reach the write
handler with their original body and must validate all uploads before storing.

## Mixed JSON and file previews

Install `precognitive_multipart(request, next, || (nested_rules(), file_rules()))`
to combine both rule sets on one write route. Send a single multipart part
named `_precognition_json` with media type `application/json` and a JSON object
as its body. Include the selected file parts under their configured names.
List JSON paths and exact file names in `Precognition-Validate-Only`. Both rule
sets contribute field errors to a single 422 response. JSON rules can consult
unselected values from the same object. A literal selector that matches a
configured upload selects the file rule. A wildcard selects only JSON fields.
An application/json preview on the same route runs the JSON rules alone.

The middleware enforces the route body limit, a separate 2 MiB ceiling and a
limit of 64 multipart parts. Ordinary submissions continue to the write
handler, which validates and stores application data explicitly.

### Native FormData

Use `precognitive_form_data(request, next, || (nested_rules(), file_rules()))`
when an HTML form or existing browser client sends multipart directly.
Ordinary string entries such as `account[email]` and `items[0][title]` become
nested validator inputs. Use dotted names such as `items.0.image` in the
selection header and in file rule registration. With no selection header the
adapter validates all configured rules. A file part with an empty filename
represents a file input with no selected file.

Text entries stay strings. Indexed and append bracket notation is accepted
for text arrays. Duplicate scalar fields and conflicting structures produce
400. Use `precognitive_multipart` if the request needs native JSON types or
an explicit JSON envelope alongside files.

## Browser preview client

Serve the embedded ES module on your application's origin. It uses standard
`fetch`, `AbortController` and `FormData`. Your application's assets can also
import the module from their build.

```rust
use axum::{http::header, routing::get, Router};
use rf_validation::PRECOGNITION_CLIENT_JS;

let assets: Router = Router::new().route("/assets/precognition.mjs", get(|| async {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], PRECOGNITION_CLIENT_JS)
}));
```

Create one client per form or validation stream. Use it only with an endpoint
protected by the matching RustForge preview middleware. Mount application
authentication, authorization, CSRF, and throttling outside that middleware.

```js
import { createPreview } from "/assets/precognition.mjs";

const csrfToken = document.querySelector('meta[name="csrf-token"]')?.content;
const users = createPreview("/users", { csrfToken });
try {
  const result = await users.json({ email: emailInput.value }, ["email"]);
  if (result.state === "invalid") {
    emailError.textContent = result.errors.email?.[0] ?? "";
  } else if (result.state === "valid") {
    emailError.textContent = "";
  }
} catch {
  previewStatus.textContent = "Validation preview is unavailable.";
}
```

For a file preview, call
`createPreview("/uploads", { csrfToken }).files(new FormData(form), ["notes"])`.
The client sends only the named file parts, so text fields and other files in
the form stay in the browser. A selected field with no file is sent as a
selection without a part so the server can run its missing-file rule. JSON
previews can omit the field selection, and support dotted wildcard selections
when the route uses `precognitive_json_nested`. File selections use exact part
names. To preview both JSON values and files in one request, use

```js
await createPreview("/users", { csrfToken }).mixed(
  { profile: { email: emailInput.value } },
  new FormData(form),
  { jsonFields: ["profile.email"], fileFields: ["avatar"] },
);
```

The mixed request includes the complete supplied JSON object and only the
explicitly selected uploads.

The client uses POST by default. Set `method` to PUT, PATCH, or DELETE for the
corresponding write route. The default CSRF header is `X-CSRF-Token`. Set
`csrfHeader: "X-XSRF-Token"` for that convention. Tokens and credentials stay on
the current origin. A result is valid only when the server acknowledges a 204
preview. A recognized 422 carries error messages keyed by field. Render them as
text. Other responses and network errors reject with `PrecognitionError` and
its HTTP status when available.

Every call cancels the prior call on the same client. Ignore a result with
`state: "stale"`, including after calling `cancel()`. The module never follows
redirects and has no submission API. Keep the actual form submission explicit
and validate it on the server. See [Laravel 13 live validation](https://laravel.com/docs/13.x/precognition#live-validation)
for the corresponding workflow.

The browser integration test serves the embedded module and the real Axum
preview routes on loopback. Set `RF_PRECOGNITION_CHROMEDRIVER` to a local
ChromeDriver and, if necessary, `RF_PRECOGNITION_CHROME_BIN` to Chrome. Set
`RF_REACTIVE_PLAYWRIGHT` to a local Playwright package with its matching WebKit
build to run the same fixture on WebKit. The runner
uses Python 3 from PATH (`python` on Windows and `python3` elsewhere). Set
`RF_PRECOGNITION_PYTHON` to override the executable.

```sh
cargo test --offline --locked -p rf-validation --test precognition_browser -- \
  --ignored --exact browser_precognition_uses_real_json_and_multipart_routes_without_writes
```

## Typed JSON form requests

Use `Validated<T>` with a `FormRequest` for a JSON submission. The extractor
applies the Axum body limit and returns 413 when the limit is exceeded. The
typed request is deserialized and authorized, then `prepare_for_validation`
runs. Declared `rules` and `messages` are applied to the JSON object with
dotted paths and array wildcards. Use `prepare_validation_data` to reflect
typed normalization in values used by the declared rules. A rule failure calls
`fail_validation`. On success the extractor calls your consuming `validate`
hook for further checks and to produce the handler input. Put any post-check
processing for that hook in your implementation.

If your existing `validate` implementation already applies `rules()`, move its
declared rule checks to the extractor or set
`const VALIDATE_DECLARED_RULES: bool = false` in the implementation to keep its
existing checks. `form_request!` and `#[validated]` set this flag automatically
and share their checks between extraction and direct `validate()` calls.

Use `Option` fields or appropriate Serde defaults for input that should receive
a rule error when missing. A body the typed request cannot deserialize receives
400. Put route authentication, resource authorization and CSRF outside the
Precognition layer, and share the relevant rule factory between preview and
submission. For multipart submissions, parse with `rf_request::Request` and
validate uploaded bytes before storing them.
[Laravel 13 Form Request validation](https://laravel.com/docs/13.x/validation#form-request-validation)

For live feedback on typing, pass `debounceMs` to `createPreview`. The client
coalesces rapid changes and settles superseded requests as `stale` before
sending them. `preview.validating` covers both the pending delay and the request.
Call `preview.cancel()` when a form resets or unmounts.
[Laravel 13 Precognition](https://laravel.com/docs/13.x/precognition)

## Localized validation

Enable `localization` and install `axum::Extension(Arc<I18n>)` on the router.
`Validated<T: FormRequest>` and Precognition scalar rules negotiate a locale for each
request. For manual validation, call `validator.localize(shared.for_locale(tag))`.

Load `lang/{locale}/validation.json` with keys such as `required`,
`min.string`, `attributes.email`, and `custom.users.*.email.required`.
Explicit messages set through `Validator::messages` take precedence. Catalog
messages can use `:attribute`, supported rule parameters such as `:min`, and
wildcard indices such as `:position` and `:second-position`. Unknown keys
preserve the rule's normal message. Codes and response shapes remain stable.
[Language contracts and local tests](../../docs/LARAVEL_13_LANG.md)


## Laravel 13 rule inventory

[`laravel-13-rules.json`](laravel-13-rules.json) groups the official rules
and maps all 111 entries to positive and negative probes. Group names and
probe names are checked against the JSON index. See each entry for the relevant
test and feature requirements. Use strings for decimal inputs that must retain
trailing zeroes. Date comparisons take fixed, field-derived, or relative-day
boundaries. Nested distinct comparisons default to 512 candidates and expose
a configurable bound. Configure DNS and credential verification explicitly.
[Laravel 13 rule directory](https://laravel.com/docs/13.x/validation#available-validation-rules)

### Typed form requests and previews

Use `Validated<T>` to extract a typed JSON or URL-encoded request. Set
`T::authorize_request` to inspect request parts before the body is read.
`prepare_input` can normalize strings and convert URL-encoded values before
Serde deserialization. Nested bracket names such as `account[email]` become
nested fields. Duplicate and conflicting entries are rejected. The body limit
comes from the Axum route. Serve validation messages through `messages` or a
localized validator catalog.

Mount `axum::middleware::from_fn(precognitive_form_request::<T>)` on the same
write route. It reuses both authorization hooks and input preparation, chooses
`preview_rules`, and skips `pass_validation`, the typed `validate` result
hook and the write handler. Use optional fields or Serde defaults when the
browser sends partial input and let the declared rules decide presence. Wrap a
rule in `SubmitOnlyRule` to defer it to the write request. With the browser
client, call `preview.form(new FormData(form), fields)` for URL-encoded
fields. File previews use the multipart APIs.

The standard extractor returns JSON field errors. Enable `browser-forms`
and use `BrowserValidated<T>` on a session-scoped route to redirect invalid
URL-encoded forms. Implement `BrowserFormRequest` to set a local redirect path,
a named error bag and up to 16 scalar input fields suitable for redisplay.
Each retained string is capped at 1 KiB and credential or CSRF names are
rejected by the allowlist builder.
`BrowserFormFeedback::current("signup")` reads that bag during the next
request. Escape old values when rendering HTML. Precognition and clients
that prefer JSON continue to receive structured errors. Configure the session
and session-bound CSRF middleware outside both submission and preview.
[Laravel 13 form requests](https://laravel.com/docs/13.x/validation#form-request-validation) ·
[Laravel 13 Precognition](https://laravel.com/docs/13.x/precognition)


### Multipart and external lookups

Use `UploadRule` for file names, content-based media types, encoding,
optional raster dimensions, and byte limits. Keep extension checks separate
from content checks. `precognitive_uploads` runs the same upload rules against
bounded in-memory multipart data before the write handler. The middleware
does not persist uploads. In the browser, `preview.uploads(formData, { jsonFields, fileFields })` sends only explicitly selected files. Enable `image-content` for raster dimensions and AVIF/HEIF primary-image
extents. The PNG and still AVIF/HEIF fixtures are generated solid-color
images. Tests read the bundled fixtures without platform codec commands.
Signature identification does not replace sanitization or full-file decoding.

`ActiveUrlRule` and `DnsEmailRule` require an explicit `ValidationDns`.
The `dns` feature provides `LoopbackValidationDns` for a locally configured
DNS service. Applications using remote DNS supply a resolver over their
approved transport. `CurrentPasswordRule` delegates to an application
verifier bound to the authenticated principal. It skips Precognition.
