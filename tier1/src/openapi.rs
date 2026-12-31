//! Machine-readable HTTP contract (OpenAPI 3.1).
//!
//! # What is here
//!
//! [`ApiDoc`] is the whole document: info block, tags, and the endpoint list.
//! The endpoint list is the *only* hand-written copy of the surface - each
//! entry is a `#[utoipa::path]` attribute on a parameterless stub below.  The
//! request/response schemas are not copied: they are derived by
//! `#[derive(utoipa::ToSchema)]` from the real types in [`crate::request`] and
//! [`crate::result`], so a renamed or added field shows up here automatically.
//!
//! # Why stubs instead of annotating the handlers
//!
//! The same HTTP surface is served twice: by the axum server in [`crate::routes`]
//! and by the Cloudflare Worker in the `cloud` crate.  Annotating either set of
//! handlers would tie the document to that framework/runtime and hide it from
//! the other.  This module is framework-free (no axum, no worker, no tokio), so
//! both crates enable the `openapi` feature and serve byte-identical JSON from
//! [`document_json`].
//!
//! The stubs are never called.  utoipa reads the attribute at compile time and
//! emits a `PathItem`; the function body is irrelevant.
//!
//! # Drift
//!
//! The `document_covers_public_surface` test asserts the documented path set
//! equals [`EXPECTED_PATHS`] and that every operation has a summary and at
//! least one response.  Adding a route without documenting it fails the test.
//! [`EXPECTED_PATHS`] is intentionally the second (and last) hand-written list.
//!
//! # Regenerating a committed copy
//!
//! ```text
//! OPENAPI_OUT=/workspaces/web/public/openapi.json \
//!     cargo test -p tier1 openapi::tests::export_document -- --ignored
//! ```
//!
//! That is a test, not a build step: nothing is written unless you ask.

use std::sync::OnceLock;

use utoipa::OpenApi;

use crate::request::CallRequest;
use crate::result::ThumbResult;

//  Document-only types

/// JSON error envelope.  Every failing endpoint returns exactly this shape.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct ErrorBody {
    /// Human-readable failure description.
    pub error: String,
}

/// Service metadata returned by [`health`].
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct HealthInfo {
    /// Always `"ok"` while the process is serving.
    pub status: String,
    /// Major version only; minor/patch are withheld.
    pub thumbrella: u32,
    /// Thumb Cloud only: whether the supplied bearer token validated.
    ///
    /// Absent on standalone servers.  `false` does not mean the request
    /// failed - `/health` always returns 200.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<bool>,
}

/// Response body of `POST /batch` (non-streaming mode).
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct BatchResponse {
    /// One result per requested item, in completion order.
    ///
    /// `ThumbResult::status` distinguishes success, per-item failure, and
    /// `batchlimit` (the item was not processed - resend it in a smaller
    /// batch).  The array may contain `batchlimit` entries first.
    pub items: Vec<ThumbResult>,
}

/// Placeholder for a raw JPEG response body.
///
/// The bytes are the response body itself, not JSON, so the schema is
/// `type: string, format: binary` rather than utoipa's inferred `Vec<u8>`
/// array of integers.
#[derive(utoipa::ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct JpegBytes(());

//  Operations
//
// Each stub documents one HTTP operation.  Order here does not affect the
// document; the `paths(...)` list in `ApiDoc` is what pulls them in.

/// Generate one thumbnail.
///
/// The canonical path is `/thumb.jpeg`: the suffix lets CDNs and unfurlers
/// identify the response type without fetching it.
///
/// The full source URL is one query parameter, so the CDN cache key must
/// include the query string.
///
/// Response headers include `content-type: image/jpeg` only; no cache hints are
/// accepted or returned.  Use `POST /batch` for conditional requests.
///
/// Authentication is deployment-specific: `Authorization: Bearer <token>` on
/// Thumb Cloud, `x-tbr-handshake` on a standalone server that requires it.
/// A client can send both - each deployment reads the header it knows.
#[utoipa::path(
    get,
    path = "/thumb.jpeg",
    tag = "thumbnails",
    operation_id = "thumb",
    params(
        ("url" = String, Query, description = "Percent-encoded source URL (http, https, or file when local sources are enabled)."),
    ),
    security((), ("handshake" = []), ("bearer" = [])),
    responses(
        (status = 200, description = "JPEG thumbnail bytes.", body = JpegBytes, content_type = "image/jpeg"),
        (status = 400, description = "Missing or rejected `url` parameter.", body = ErrorBody),
        (status = 404, description = "Source not found.", body = ErrorBody),
        (status = 500, description = "Pipeline or upstream failure.", body = ErrorBody),
    )
)]
pub fn thumb() {}

/// Generate thumbnails for up to 12 items.
///
/// Batch thumbnail and describe: waits for every item, then returns one JSON
/// object.  Items past the limit come back with `status: "batchlimit"` so the
/// caller can resend them.
///
/// With `accept: application/x-ndjson` the response is instead a stream of
/// newline-delimited `ThumbResult` objects (progress snapshots included),
/// still one item per line and still status 200.
///
/// Authentication is deployment-specific: `Authorization: Bearer <token>` on
/// Thumb Cloud, `x-tbr-handshake` on a standalone server that requires it.
/// A client can send both - each deployment reads the header it knows.
#[utoipa::path(
    post,
    path = "/batch",
    tag = "thumbnails",
    operation_id = "batch",
    request_body = CallRequest,
    security((), ("handshake" = []), ("bearer" = [])),
    responses(
        (status = 200, description = "Per-item results (or NDJSON when requested).", body = BatchResponse),
        (status = 400, description = "Malformed item; the whole batch is rejected.", body = ErrorBody),
        (status = 413, description = "Request body exceeds the 256 KB limit."),
        (status = 503, description = "Server at capacity; retry later.", body = ErrorBody),
    )
)]
pub fn batch() {}

/// Liveness probe.
///
/// Public in both deployments: it never requires authentication, and a request
/// carrying a bad token still succeeds.
///
/// On Thumb Cloud an `Authorization: Bearer <token>` header is optional.  If
/// present, the token is validated and reported as `token` in the body, which
/// makes `/check` a cheap auth check and cache warmer - but the status is the
/// same whether the token is valid, invalid, or absent.  Standalone servers
/// ignore the header; when they run with `TBR_HANDSHAKE` they require the
/// handshake header like the other service endpoints.
///
/// `/check` is the client readiness probe; `/wake` is reserved for speculative
/// tier handoff warmups.
#[utoipa::path(
    get,
    path = "/health",
    tag = "service",
    operation_id = "health",
    security(()),
    responses(
        (status = 200, description = "Service is serving.", body = HealthInfo),
        (status = 429, description = "Too many requests from this client."),
    )
)]
pub fn health() {}

/// Client readiness and authentication check.
///
/// Identical to `/health`, but recorded separately so client verification
/// requests can be distinguished from liveness probes and tier wakeups.
#[utoipa::path(
    get,
    path = "/check",
    tag = "service",
    operation_id = "check",
    security(()),
    responses(
        (status = 200, description = "Service is ready; optional cloud token validity is reported.", body = HealthInfo),
        (status = 429, description = "Too many requests from this client."),
    )
)]
pub fn check() {}

/// Static placeholder icon for a file kind.
///
/// Available at `/placeholder/image.jpeg` and the other kind names.  Intended
/// for direct use by clients and CDNs: the bodies are static, ETagged, and
/// long-cached.  Nothing in the API returns these URLs - this is a standalone
/// media resource, not part of a request/response flow.
#[utoipa::path(
    get,
    path = "/placeholder/{kind}",
    tag = "service",
    operation_id = "placeholder",
    params(
        ("kind" = String, Path, description = "File kind plus `.jpeg`, e.g. `image.jpeg`, `video.jpeg`."),
    ),
    security(()),
    responses(
        (status = 200, description = "JPEG placeholder bytes.", body = JpegBytes, content_type = "image/jpeg"),
        (status = 304, description = "Not modified (ETag match)."),
        (status = 404, description = "Unknown kind.", body = ErrorBody),
    )
)]
pub fn placeholder() {}

//  The document

/// Long-form API description.  Kept as a const so the markdown reads as prose
/// instead of one escaped line inside the derive attribute.
const INFO_DESCRIPTION: &str = "\
Fast thumbnail server for online media.  One canonical 250x200 JPEG profile; \
callers choose the source, not the output.

The same HTTP surface is served by two interchangeable deployments: the \
standalone `thumbrella` binary and Thumb Cloud.  Paths, parameters, and \
response bodies are identical - only authentication differs.

- Thumb Cloud: `Authorization: Bearer <token>` is required for `/thumb.jpeg` \
and `/batch`; `/health` is public and validates a token only if one is sent.
- Standalone: open by default.  When started with `TBR_HANDSHAKE`, the service \
endpoints (`/thumb.jpeg`, `/batch`, `/health`, `/wake`, `/check`) require \
`x-tbr-handshake: <secret>`; `/placeholder/...`, pins, the favicon, and the \
landing page stay public.

Each deployment reads the header it knows and ignores the other, so a client \
that sends both `Authorization` and `x-tbr-handshake` works unchanged against \
either.";

/// The complete OpenAPI document.
///
/// Registered paths pull in their referenced schemas automatically.  Two
/// groups are deliberately absent:
///
/// - `POST /handoff` and the `/cache/*` family - server-to-server plumbing,
///   not a client API.
/// - `GET /pin/{filename}` - pin ids are opaque and unguessable and are handed
///   to clients as `ThumbResult.pin` values.  Treating them as discoverable
///   endpoints would invite guessing; the value is documented on the field
///   that returns it instead.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Thumbrella",
        version = env!("CARGO_PKG_VERSION"),
        description = INFO_DESCRIPTION,
        license(name = "Apache-2.0", url = "https://www.apache.org/licenses/LICENSE-2.0"),
    ),
    servers(
        (url = "/", description = "The server this document was fetched from."),
    ),
    tags(
        (name = "thumbnails", description = "Thumbnail production and resolution."),
        (name = "service", description = "Health and static assets."),
    ),
    paths(thumb, batch, health, check, placeholder),
)]
pub struct ApiDoc;

/// Paths the public document must describe, sorted for comparison.
///
/// This is the second and last hand-written list in the crate.  It exists so a
/// new route cannot be added without updating the document: the test fails
/// until both sides agree.
#[cfg_attr(not(test), allow(dead_code))]
pub const EXPECTED_PATHS: [&str; 5] =
    ["/batch", "/check", "/health", "/placeholder/{kind}", "/thumb.jpeg"];

/// The document as a value.
///
/// Security schemes are attached here rather than in the derive: utoipa 6
/// accepts only `schemas`/`responses` under `components(...)`, and the
/// per-operation requirement lists name schemes that must exist.  Every
/// generation operation lists the empty requirement first, meaning auth is
/// optional - self-hosted servers are open unless `TBR_HANDSHAKE` is set, and
/// the hosted Worker requires a bearer token.
pub fn document() -> utoipa::openapi::OpenApi {
    use utoipa::openapi::security::{ApiKey, ApiKeyValue, Http, HttpAuthScheme, SecurityScheme};

    let mut doc = ApiDoc::openapi();
    let components = doc.components.get_or_insert_with(Default::default);
    components.security_schemes.insert(
        "handshake".to_string(),
        SecurityScheme::ApiKey(ApiKey::Header(ApiKeyValue::with_description(
            "x-tbr-handshake",
            "Standalone servers, and only when TBR_HANDSHAKE is set. Thumb Cloud ignores this header.",
        )))
        .into(),
    );
    components.security_schemes.insert(
        "bearer".to_string(),
        {
            let mut scheme = Http::new(HttpAuthScheme::Bearer);
            scheme.description = Some(
                "Thumb Cloud only: required for /thumb.jpeg and /batch, optional on /check and /health. \
                 Standalone servers ignore this header."
                    .to_string(),
            );
            SecurityScheme::Http(scheme).into()
        },
    );
    doc
}

/// The document as compact JSON, built once per process.
///
/// Served verbatim by both the axum server and the Cloudflare Worker.
pub fn document_json() -> &'static str {
    static JSON: OnceLock<String> = OnceLock::new();
    JSON.get_or_init(|| serde_json::to_string(&document()).expect("OpenAPI document is serialisable"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed() -> serde_json::Value {
        serde_json::from_str(document_json()).expect("document_json is valid JSON")
    }

    #[test]
    fn document_is_openapi_3() {
        let doc = parsed();
        let version = doc["openapi"].as_str().expect("openapi version field");
        assert!(version.starts_with("3."), "unexpected OpenAPI version: {version}");
    }

    #[test]
    fn document_covers_public_surface() {
        let doc = parsed();
        let paths = doc["paths"].as_object().expect("paths object");

        let mut found: Vec<&str> = paths.keys().map(String::as_str).collect();
        found.sort_unstable();
        let mut expected = EXPECTED_PATHS.to_vec();
        expected.sort_unstable();
        assert_eq!(found, expected, "documented paths drifted from EXPECTED_PATHS");

        for (path, item) in paths {
            let operations = item.as_object().expect("path item is an object");
            assert!(!operations.is_empty(), "{path} documents no operations");
            for (method, operation) in operations {
                assert!(
                    operation["summary"].is_string(),
                    "{method} {path} has no summary"
                );
                assert!(
                    operation["responses"].as_object().is_some_and(|r| !r.is_empty()),
                    "{method} {path} documents no responses"
                );
            }
        }
    }

    #[test]
    fn schemas_are_derived_from_the_real_types() {
        let doc = parsed();
        let schemas = doc["components"]["schemas"]
            .as_object()
            .expect("components.schemas");
        for name in ["ThumbResult", "ThumbMedia", "CallRequest", "ThumbObject"] {
            assert!(schemas.contains_key(name), "missing schema {name}");
        }
        // base64 thumbnail must be a string, not an integer array.
        assert_eq!(schemas["ThumbMedia"]["properties"]["thumbnail"]["type"], "string");
        // free-form properties stay an object with no fixed keys.
        assert_eq!(schemas["ThumbMedia"]["properties"]["properties"]["type"], "object");
    }

    /// Write a pretty-printed copy for docs/clients/codegen.
    ///
    /// Ignored by default so the test suite never touches the tree:
    /// `OPENAPI_OUT=<path> cargo test -p tier1 export_document -- --ignored`
    #[test]
    #[ignore]
    fn export_document() {
        let out = std::env::var("OPENAPI_OUT").expect("set OPENAPI_OUT to an output path");
        let json = serde_json::to_string_pretty(&document()).expect("serialise document");
        std::fs::write(&out, json + "\n").expect("write document");
        eprintln!("wrote {out}");
    }
}
