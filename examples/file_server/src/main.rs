mod auth;
mod db;
mod handlers;
// mod handlers_v2; // Commented out due to compilation issues
mod api;
mod minimal;
mod models;
#[cfg(test)]
mod test;
mod working;

use anyhow::Result;
use axum::Router;
use std::net::SocketAddr;
use tower_http::services::ServeDir;

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize logging
    tracing_subscriber::fmt::init();

    // The mock API has no persistence; do not create an unused database or upload directory.
    let app = build_router(std::path::Path::new("static"));

    // Run the server
    let addr = SocketAddr::from(([127, 0, 0, 1], 3000));
    println!("File server running on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

fn build_router(static_dir: &std::path::Path) -> Router {
    Router::new()
        .nest("/api", api::create_routes())
        // Uploads are private; the demo API has no verified download authorization.
        .nest_service("/", ServeDir::new(static_dir))
}

#[cfg(test)]
mod route_tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn mock_account_and_metadata_routes_need_no_database_or_uploads() {
        let root = tempfile::tempdir().unwrap();
        let static_dir = root.path().join("static");
        std::fs::create_dir(&static_dir).unwrap();
        let app = build_router(&static_dir);

        let register = app.clone().oneshot(Request::builder()
            .method("POST").uri("/api/auth/register")
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"username":"fixture","email":"fixture@example.invalid","password":"synthetic-not-a-real-password"}"#)).unwrap()).await.unwrap();
        assert_eq!(register.status(), StatusCode::OK);
        let user: serde_json::Value =
            serde_json::from_slice(&to_bytes(register.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(user["username"], "fixture");
        assert!(user.get("password_hash").is_none());

        let login = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        r#"{"username":"fixture","password":"synthetic-not-a-real-password"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::OK);
        let login_body: serde_json::Value =
            serde_json::from_slice(&to_bytes(login.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(login_body["user"]["username"], "fixture");
        let bearer = format!("Bearer {}", login_body["token"].as_str().unwrap());
        for (path, field, expected) in [
            ("/api/users/me", "username", "demo_user"),
            ("/api/files/fixture-id", "id", "fixture-id"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header("Authorization", &bearer)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let payload: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                    .unwrap();
            assert_eq!(payload[field], expected);
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(&static_dir).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn public_assets_available_and_private_uploads_not_served() {
        let root = tempfile::tempdir().unwrap();
        let static_dir = root.path().join("static");
        let uploads_dir = root.path().join("uploads");
        std::fs::create_dir(&static_dir).unwrap();
        std::fs::create_dir(&uploads_dir).unwrap();
        std::fs::write(static_dir.join("index.html"), b"public fixture").unwrap();
        std::fs::write(uploads_dir.join("private.txt"), b"synthetic confidential bytes").unwrap();
        let app = build_router(&static_dir);
        for (path, expected) in
            [("/", b"public fixture".as_slice()), ("/api/health", b"OK".as_slice())]
        {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap().as_ref(), expected);
        }
        for (method, range, bearer) in [
            ("GET", None, None),
            ("GET", None, Some("Bearer demo-token")),
            ("HEAD", None, None),
            ("GET", Some("bytes=0-4"), None),
        ] {
            let mut request = Request::builder().method(method).uri("/files/private.txt");
            if let Some(range) = range {
                request = request.header("Range", range);
            }
            if let Some(bearer) = bearer {
                request = request.header("Authorization", bearer);
            }
            let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
            let status = response.status();
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_ne!(
                body.as_ref(),
                b"synthetic confidential bytes",
                "raw uploads must not return file bytes (status {status})"
            );
            assert_eq!(status, StatusCode::NOT_FOUND, "raw uploads must not be served");
        }
        let response = app
            .clone()
            .oneshot(Request::builder().uri("/api/files").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/files")
                    .header("Authorization", "Bearer demo-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let files: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(files[0]["filename"], "example.txt");
        assert_eq!(
            std::fs::read(uploads_dir.join("private.txt")).unwrap(),
            b"synthetic confidential bytes"
        );
    }
}
