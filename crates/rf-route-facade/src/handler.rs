//! Compatibility exports for controller handlers.

pub use rf_routing::facade::handler::*;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::Request;
    use http::StatusCode;

    #[tokio::test]
    async fn test_handler_func() {
        let handler = handler_fn(|_req: Request| async { (StatusCode::OK, "Hello, World!") });

        let req = Request::new(Body::empty());
        let response = handler.call(req).await;

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_into_handler() {
        let func = |_req: Request| async { "Test response" };

        let handler = func.into_handler();
        let req = Request::new(Body::empty());
        let response = handler.call(req).await;

        assert_eq!(response.status(), StatusCode::OK);
    }
}
