//! Serves the admin UI, a website that uses the admin API.
//!
//! The files are part of the program, see `build.rs`. They contain no data of this server, so they
//! need no authentication. The UI asks for the token and sends it with its requests to the API.

use axum::{
    extract::Path,
    http::{
        header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE},
        StatusCode,
    },
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Router,
};
use tower_http::compression::CompressionLayer;

/// Path in `ui/dist` and content of each file.
pub type Files = &'static [(&'static str, &'static [u8])];

/// The files of the UI. Empty if it was not built before the server.
pub static FILES: Files = include!(concat!(env!("OUT_DIR"), "/ui_files.rs"));

/// The UI only loads its own files and only sends requests to this server.
const UI_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; \
    style-src 'self'; font-src 'self'; img-src 'self'; connect-src 'self'; base-uri 'none'; \
    form-action 'none'; frame-ancestors 'none'";

/// Creates the routes for the UI at `/ui/`.
pub fn router(files: Files) -> Router {
    Router::new()
        .route("/", get(|| async { Redirect::temporary("/ui/") }))
        .route("/ui", get(|| async { Redirect::temporary("/ui/") }))
        .route("/ui/", get(move || async move { serve(files, "index.html") }))
        .route(
            "/ui/{*path}",
            get(move |Path(path): Path<String>| async move { serve(files, &path) }),
        )
        .layer(CompressionLayer::new())
}

fn serve(files: Files, path: &str) -> Response {
    let find = |path: &str| files.iter().find(|(name, _)| *name == path);
    // The other paths are pages of the UI, which finds out itself what to show
    let page = || {
        if path.starts_with("assets/") {
            None
        } else {
            find("index.html")
        }
    };

    let Some((name, content)) = find(path).or_else(page) else {
        let message = if files.is_empty() {
            "This build of Prism does not contain the admin UI. ui/README.md describes how to add it."
        } else {
            "Not found"
        };
        return (StatusCode::NOT_FOUND, message).into_response();
    };

    // The names in assets/ contain a hash of the content
    let is_unchangeable = name.starts_with("assets/");
    let cache_control = if is_unchangeable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let headers = [
        (CONTENT_TYPE, content_type(name)),
        (CACHE_CONTROL, cache_control),
        (CONTENT_SECURITY_POLICY, UI_CONTENT_SECURITY_POLICY),
    ];
    (headers, *content).into_response()
}

fn content_type(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}
