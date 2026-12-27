//! Checks how the admin server delivers the UI.

use super::{
    access::{send, Servers, NO_HEADER, TOKEN},
    *,
};
use axum::{
    http::{header, Method},
    response::Response,
};
use server::admin::ui::{self, Files};

const FILES: Files = &[
    ("assets/index-a1b2.js", b"console.log(1)"),
    ("icon.svg", b"<svg/>"),
    ("index.html", b"<!doctype html>"),
];

async fn get_file(files: Files, path: &str) -> (Response, String) {
    let mut response = send(&ui::router(files), Method::GET, path, NO_HEADER, None).await;
    let body = std::mem::take(response.body_mut());
    let body = axum::body::to_bytes(body, usize::MAX).await.expect("body");
    (response, String::from_utf8(body.to_vec()).expect("text"))
}

#[tokio::test]
async fn ui_files_are_served() {
    for (path, content_type, cache_control, content) in [
        ("/ui/", "text/html; charset=utf-8", "no-cache", "<!doctype html>"),
        // Pages of the UI
        ("/ui/providers", "text/html; charset=utf-8", "no-cache", "<!doctype html>"),
        ("/ui/providers/my.node", "text/html; charset=utf-8", "no-cache", "<!doctype html>"),
        ("/ui/icon.svg", "image/svg+xml", "no-cache", "<svg/>"),
        (
            "/ui/assets/index-a1b2.js",
            "text/javascript; charset=utf-8",
            "public, max-age=31536000, immutable",
            "console.log(1)",
        ),
    ] {
        let (response, body) = get_file(FILES, path).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()[header::CONTENT_TYPE], content_type, "{path}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], cache_control, "{path}");
        assert_eq!(body, content, "{path}");
    }

    // The browser must not get a page instead of a script of an older version
    let (response, _) = get_file(FILES, "/ui/assets/index-old.js").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    for path in ["/", "/ui"] {
        let (response, _) = get_file(FILES, path).await;
        assert_eq!(response.headers()[header::LOCATION], "/ui/");
    }
}

#[tokio::test]
async fn build_without_ui_says_so() {
    let (response, body) = get_file(&[], "/ui/").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(body.contains("does not contain the admin UI"));
}

#[tokio::test]
async fn ui_can_be_turned_off_and_needs_no_token() {
    for ui_enabled in [true, false] {
        let mut config = create_test_config_no_auth();
        config.admin.admin_token = Some(TOKEN.to_string());
        config.admin.ui_enabled = ui_enabled;
        let servers = Servers::start_with(&config).await;

        let status = servers.admin(Method::GET, "/", NO_HEADER, None).await.0;
        assert_eq!(status == StatusCode::TEMPORARY_REDIRECT, ui_enabled, "{status}");
        // The API needs the token either way
        assert_eq!(servers.admin_status(NO_HEADER).await, StatusCode::UNAUTHORIZED);
        assert_eq!(servers.admin_status(("X-Admin-Token", TOKEN)).await, StatusCode::OK);
    }
}

#[tokio::test]
async fn other_websites_cannot_show_the_admin_server() {
    let servers = Servers::start(false, Some(TOKEN)).await;
    for path in ["/ui/", "/admin/system/info", "/admin/swagger-ui/", "/unknown"] {
        let response = send(&servers.admin, Method::GET, path, NO_HEADER, None).await;
        let headers = response.headers();
        assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY", "{path}");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{path}");
        let policy = headers[header::CONTENT_SECURITY_POLICY].to_str().expect("text");
        assert!(policy.contains("frame-ancestors 'none'"), "{path}");
    }

    let (response, _) = get_file(FILES, "/ui/").await;
    let policy = response.headers()[header::CONTENT_SECURITY_POLICY].to_str().expect("text");
    assert!(policy.contains("script-src 'self';"));
    assert!(!policy.contains("unsafe"));
}
