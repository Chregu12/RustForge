pub mod app;

#[cfg(test)]
mod scaffold_application;

#[cfg(test)]
mod tests {
    use super::{app, scaffold_application};
    use async_trait::async_trait;
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
        middleware,
        routing::get,
        Router,
    };
    use rf_api::{FoundryInvoker, HttpServer};
    use rf_domain::{CommandDescriptor, CommandKind};
    use rf_plugins::{
        CommandContext, CommandError, CommandResult, CommandStatus, ExecutionOptions,
        FoundryCommand, ResponseFormat,
    };
    use serde_json::{json, Value};
    use std::sync::Arc;
    use tower::ServiceExt;

    struct RunJob(CommandDescriptor);

    #[async_trait]
    impl FoundryCommand for RunJob {
        fn descriptor(&self) -> &CommandDescriptor {
            &self.0
        }

        async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
            app::jobs::publish_reports_job::PublishReportsJob {}
                .handle(&ctx)
                .await
                .map_err(CommandError::Message)?;
            Ok(CommandResult::success("job completed"))
        }
    }

    #[tokio::test]
    async fn generated_command_and_job_report_unimplemented_work() {
        let scratch = tempfile::tempdir().unwrap();
        let foundry = scaffold_application::scaffold_app(scratch.path(), json!({}));
        let command = app::commands::sync_external_api_command::SyncExternalApiCommand::new();
        assert_eq!(command.descriptor().category, CommandKind::Utility);
        assert_eq!(command.descriptor().name, "sync_external_api");
        foundry.registry().register(Arc::new(command)).unwrap();
        let result = foundry
            .dispatch(
                "sync_external_api",
                vec![],
                ResponseFormat::Json,
                ExecutionOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(result.status, CommandStatus::Failure);
        let failure = result.error.unwrap();
        assert_eq!(failure.code, "COMMAND_NOT_IMPLEMENTED");
        assert_eq!(failure.status, 501);
        assert!(failure.message.contains("execute"));

        foundry
            .registry()
            .register(Arc::new(RunJob(
                CommandDescriptor::builder("fixture.run_job", "run:job")
                    .category(CommandKind::Utility)
                    .build(),
            )))
            .unwrap();
        let failure = foundry
            .dispatch(
                "run:job",
                vec![],
                ResponseFormat::Json,
                ExecutionOptions::default(),
            )
            .await
            .unwrap_err();
        assert!(failure.to_string().contains("PublishReportsJob handler"));
    }

    #[tokio::test]
    async fn generated_auth_endpoints_validate_then_return_501() {
        let scratch = tempfile::tempdir().unwrap();
        let app = scaffold_application::scaffold_app(scratch.path(), json!({}));
        let router = app::http::kernel::build(HttpServer::new(FoundryInvoker::new(app)));
        let routes = [
            (
                "/auth/login",
                json!({"email":"test@example.com","password":"Fixture#123"}),
                StatusCode::NOT_IMPLEMENTED,
                "AUTH_NOT_IMPLEMENTED",
            ),
            (
                "/auth/register",
                json!({"email":"test@example.com","password":"Fixture#123","password_confirmation":"Fixture#123"}),
                StatusCode::NOT_IMPLEMENTED,
                "AUTH_NOT_IMPLEMENTED",
            ),
            (
                "/auth/logout",
                json!({}),
                StatusCode::NOT_IMPLEMENTED,
                "AUTH_NOT_IMPLEMENTED",
            ),
            (
                "/auth/login",
                json!({"email":"invalid","password":"Fixture#123"}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "VALIDATION",
            ),
            (
                "/auth/register",
                json!({"email":"test@example.com","password":"Fixture#123","password_confirmation":"different-value"}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "VALIDATION",
            ),
        ];
        for (path, payload, expected, code) in routes {
            let response = router
                .clone()
                .oneshot(
                    Request::post(path)
                        .header("content-type", "application/json")
                        .body(Body::from(payload.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{path}");
            assert!(!response.headers().contains_key("set-cookie"), "{path}");
            let body = to_bytes(response.into_body(), 8192).await.unwrap();
            let error: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(error["code"], code, "{path}");
            assert!(error.get("token").is_none(), "{path}");
            assert!(!error.to_string().contains("Fixture#123"), "{path}");
            assert!(!error.to_string().contains("different-value"), "{path}");
        }
    }

    #[tokio::test]
    async fn generated_middleware_cannot_admit_a_placeholder_credential() {
        let router = Router::new()
            .route("/locked", get(|| async { "protected route" }))
            .layer(middleware::from_fn(
                app::http::middleware::require_credentials::require_credentials,
            ));
        for token in ["my-secret-token", "fixture-only-header"] {
            let response = router
                .clone()
                .oneshot(
                    Request::get("/locked")
                        .header("x-api-token", token)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
            let body = to_bytes(response.into_body(), 4096).await.unwrap();
            assert!(!String::from_utf8_lossy(&body).contains("protected route"));
        }
    }
}
