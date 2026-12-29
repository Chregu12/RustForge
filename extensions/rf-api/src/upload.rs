use crate::error::{HttpError, HttpResult};
use crate::http::AppState;
use crate::JsonResponse;
use axum::{
    extract::{
        multipart::{Multipart, MultipartError},
        State,
    },
    http::StatusCode,
};
use rf_plugins::{AppError, AppResult};
use uuid::Uuid;

#[derive(serde::Serialize)]
pub struct UploadResponse {
    pub path: String,
    pub url: String,
    pub size: u64,
    pub mime_type: String,
}

const MAX_FILE_BYTES: usize = 50 * 1024 * 1024;

/// Store the first non-empty filename part. The client filename is never a
/// storage path. Mount this route behind authorization, enforce a request body
/// limit, and serve files as attachments on a separate origin. Header checks
/// only catch type mismatches; applications handling untrusted documents need
/// their own scanning and publication policy.
pub async fn upload_file(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> HttpResult<JsonResponse<UploadResponse>> {
    while let Some(mut field) = multipart.next_field().await.map_err(parse_error)? {
        if field.file_name().is_none_or(|name| name.trim().is_empty()) {
            continue;
        }
        let mime_type = field
            .content_type()
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let extension = upload_extension(&mime_type)?;
        let mut contents = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(parse_error)? {
            if chunk.len() > MAX_FILE_BYTES - contents.len() {
                return Err(too_large().into());
            }
            contents.extend_from_slice(&chunk);
        }
        validate_content(extension, &contents)?;

        let file_service = state.file_service();
        let key = format!("{}.{}", Uuid::new_v4(), extension);
        let size = contents.len() as u64;
        let path = file_service
            .store(contents, &key, Some("public"))
            .await
            .map_err(|_| storage_error("STORE_FAILED"))?;
        let url = file_service
            .url(&path, Some("public"))
            .map_err(|_| storage_error("URL_RESOLUTION_FAILED"))?;

        return Ok(JsonResponse::created(UploadResponse {
            path,
            url,
            size,
            mime_type,
        }));
    }

    Err(HttpError::from(
        AppError::validation("file", "No file uploaded")
            .with_status(StatusCode::BAD_REQUEST.as_u16()),
    ))
}

fn upload_extension(mime_type: &str) -> AppResult<&'static str> {
    match mime_type {
        "image/jpeg" => Ok("jpg"),
        "image/png" => Ok("png"),
        "image/gif" => Ok("gif"),
        "application/pdf" => Ok("pdf"),
        "application/msword" => Ok("doc"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Ok("docx"),
        "text/plain" => Ok("txt"),
        _ => Err(AppError::validation("mime_type", "File type not allowed")
            .with_status(StatusCode::BAD_REQUEST.as_u16())),
    }
}

fn validate_content(extension: &str, contents: &[u8]) -> AppResult<()> {
    let valid_header = match extension {
        "jpg" => contents.starts_with(b"\xff\xd8\xff"),
        "png" => contents.starts_with(b"\x89PNG\r\n\x1a\n"),
        "gif" => contents.starts_with(b"GIF87a") || contents.starts_with(b"GIF89a"),
        "pdf" => contents.starts_with(b"%PDF-"),
        "doc" => contents.starts_with(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"),
        "docx" => contents.starts_with(b"PK\x03\x04"),
        "txt" => !contents.contains(&0) && std::str::from_utf8(contents).is_ok(),
        _ => false,
    };
    if !valid_header {
        return Err(
            AppError::validation("file", "File content does not match its type")
                .with_status(StatusCode::BAD_REQUEST.as_u16()),
        );
    }

    // Keep the legacy script indicators, including mixed-case spellings.
    // Scan bytes without allocating a second copy of the upload.
    for (offset, byte) in contents.iter().enumerate() {
        let rest = &contents[offset..];
        let starts = |s: &[u8]| {
            rest.get(..s.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(s))
        };
        let suspicious = match byte.to_ascii_lowercase() {
            b'<' => starts(b"<?php") || starts(b"<%=") || starts(b"<script"),
            b'j' => starts(b"javascript:"),
            b'o' => starts(b"onerror=") || starts(b"onload="),
            _ => false,
        };
        if suspicious {
            return Err(
                AppError::new("SUSPICIOUS_FILE", "Suspicious file content detected")
                    .with_status(StatusCode::BAD_REQUEST.as_u16()),
            );
        }
    }
    Ok(())
}

fn too_large() -> AppError {
    AppError::validation("file", "Upload exceeds the configured size limit")
        .with_status(StatusCode::PAYLOAD_TOO_LARGE.as_u16())
}

fn parse_error(error: MultipartError) -> AppError {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return too_large();
    }
    AppError::new("MULTIPART_ERROR", "Invalid multipart upload")
        .with_status(StatusCode::BAD_REQUEST.as_u16())
}

fn storage_error(code: &str) -> AppError {
    tracing::error!(code, "upload storage operation failed");
    AppError::new(code, "Storage operation failed")
        .with_status(StatusCode::INTERNAL_SERVER_ERROR.as_u16())
}
