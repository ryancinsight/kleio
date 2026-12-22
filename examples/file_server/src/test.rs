use axum::{http::StatusCode, response::IntoResponse, routing::get, Json, Router};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct TestPayload {
    message: String,
}

// Simple handler
async fn hello() -> &'static str {
    "Hello, World!"
}

// Handler with JSON
async fn json_handler() -> Json<TestPayload> {
    Json(TestPayload { message: "Hello from JSON".to_string() })
}

// Handler with Result
async fn result_handler() -> Result<Json<TestPayload>, StatusCode> {
    Ok(Json(TestPayload { message: "Hello from Result".to_string() }))
}

// Custom error type
#[derive(Debug)]
struct MyError;

impl IntoResponse for MyError {
    fn into_response(self) -> axum::response::Response {
        (StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong").into_response()
    }
}

// Handler with custom error
async fn custom_error_handler() -> Result<Json<TestPayload>, MyError> {
    Ok(Json(TestPayload { message: "Hello with custom error".to_string() }))
}

pub fn test_routes() -> Router {
    Router::new()
        .route("/", get(hello))
        .route("/json", get(json_handler))
        .route("/result", get(result_handler))
        .route("/custom", get(custom_error_handler))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_handlers_compile() {
        let app = test_routes();
        for (path, expected) in [
            ("/", "Hello, World!"),
            ("/json", "Hello from JSON"),
            ("/result", "Hello from Result"),
            ("/custom", "Hello with custom error"),
        ] {
            let response = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            if path == "/" {
                assert_eq!(body.as_ref(), expected.as_bytes());
            } else {
                let payload: TestPayload = serde_json::from_slice(&body).unwrap();
                assert_eq!(payload.message, expected);
            }
        }
    }
}
