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

    const WORKER_ROOT: &str = "KLEIO_FILE_SERVER_WITNESS_ROOT";
    const WORKER_NONCE: &str = "KLEIO_FILE_SERVER_WITNESS_NONCE";
    const MARKER: &str = ".kleio-file-server-witness";

    fn worker(cwd: &std::path::Path) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--ignored",
                "--exact",
                "route_tests::private_upload_route_worker",
                "--nocapture",
            ])
            .current_dir(cwd)
            .env_remove(WORKER_ROOT)
            .env_remove(WORKER_NONCE);
        command
    }

    #[test]
    fn public_assets_available_and_private_uploads_not_served() {
        let root = tempfile::tempdir().unwrap();
        // Direct invocation of ignored fixture tests must never write into the caller's cwd.
        let direct = worker(root.path()).output().unwrap();
        assert!(direct.status.success());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

        let nonce = uuid::Uuid::new_v4().to_string();
        let missing_marker = worker(root.path())
            .env(WORKER_ROOT, root.path())
            .env(WORKER_NONCE, &nonce)
            .output()
            .unwrap();
        assert!(!missing_marker.status.success());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

        std::fs::write(root.path().join(MARKER), &nonce).unwrap();
        let wrong_nonce = worker(root.path())
            .env(WORKER_ROOT, root.path())
            .env(WORKER_NONCE, "not-the-parent-nonce")
            .output()
            .unwrap();
        assert!(!wrong_nonce.status.success());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        let unrelated = tempfile::tempdir().unwrap();
        std::fs::write(unrelated.path().join("sentinel"), b"unrelated fixture").unwrap();
        let wrong_root = worker(unrelated.path())
            .env(WORKER_ROOT, root.path())
            .env(WORKER_NONCE, &nonce)
            .output()
            .unwrap();
        assert!(!wrong_root.status.success());
        assert_eq!(std::fs::read(unrelated.path().join("sentinel")).unwrap(), b"unrelated fixture");
        assert_eq!(std::fs::read_dir(unrelated.path()).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);

        let output = worker(root.path())
            .env(WORKER_ROOT, root.path())
            .env(WORKER_NONCE, &nonce)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    #[ignore = "subprocess fixture"]
    async fn private_upload_route_worker() {
        let (Some(root), Ok(nonce)) = (std::env::var_os(WORKER_ROOT), std::env::var(WORKER_NONCE))
        else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        let metadata = std::fs::symlink_metadata(&root).unwrap();
        assert!(metadata.is_dir() && !metadata.file_type().is_symlink());
        assert_eq!(
            std::fs::canonicalize(&root).unwrap(),
            std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap()
        );
        let marker = root.join(MARKER);
        let metadata = std::fs::symlink_metadata(&marker).unwrap();
        assert!(metadata.is_file() && !metadata.file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(marker).unwrap(), nonce);
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            1,
            "worker requires a pristine parent-owned fixture directory"
        );
        // Relative paths intentionally match the historical router's working-directory lookup.
        let static_dir = root.join("static");
        let uploads_dir = root.join("uploads");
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
