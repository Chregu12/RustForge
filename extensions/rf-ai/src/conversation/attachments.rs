//! Bounded, private browser attachments for revision-checked conversation turns.

use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use super::{ChatProvider, ConversationError, ConversationResult, ThreadId, UserConversations};
use crate::ContentBlock;

pub(crate) const MAX_ATTACHMENT_BYTES: usize = 2 * 1024 * 1024;
const THREAD_ATTACHMENTS: i64 = 8;
const RETENTION_SECONDS: i64 = 86_400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub id: Uuid,
    pub name: String,
    pub media_type: String,
    pub size: usize,
}

pub(super) async fn initialize(tx: &mut Transaction<'_, Sqlite>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_ai_attachments (
            id TEXT PRIMARY KEY, thread_id TEXT NOT NULL REFERENCES rf_ai_threads(id) ON DELETE CASCADE,
            name TEXT NOT NULL, media_type TEXT NOT NULL, body BLOB NOT NULL, expires_at INTEGER NOT NULL
        )",
    ).execute(&mut **tx).await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS rf_ai_attachments_expiry ON rf_ai_attachments(expires_at)",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS rf_ai_attachments_thread ON rf_ai_attachments(thread_id)",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_ai_attachment_pins (
            attachment TEXT NOT NULL REFERENCES rf_ai_attachments(id) ON DELETE CASCADE,
            job TEXT NOT NULL,
            PRIMARY KEY (attachment,job)
        )",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS rf_ai_attachment_pins_job ON rf_ai_attachment_pins(job)",
    )
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_ai_turn_attachment_keys (
            thread_id TEXT NOT NULL, revision INTEGER NOT NULL, ids TEXT NOT NULL,
            PRIMARY KEY (thread_id,revision),
            FOREIGN KEY (thread_id,revision) REFERENCES rf_ai_turns(thread_id,revision) ON DELETE CASCADE
        )",
    ).execute(&mut **tx).await?;
    Ok(())
}

fn supported(media_type: &str, bytes: &[u8]) -> bool {
    match media_type {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        "application/pdf" => bytes.starts_with(b"%PDF-"),
        "text/plain" => std::str::from_utf8(bytes).is_ok_and(|text| !text.contains('\0')),
        _ => false,
    }
}

pub(crate) fn native_block(bytes: Vec<u8>) -> ConversationResult<ContentBlock> {
    if bytes.is_empty() || bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(ConversationError::AttachmentLimit);
    }
    let media_type = [
        "image/png",
        "image/jpeg",
        "image/webp",
        "application/pdf",
        "text/plain",
    ]
    .into_iter()
    .find(|format| supported(format, &bytes))
    .ok_or(ConversationError::InvalidAttachment)?;
    Ok(match media_type {
        "text/plain" => ContentBlock::text_document(
            String::from_utf8(bytes).map_err(|_| ConversationError::InvalidAttachment)?,
        ),
        "application/pdf" => ContentBlock::document(media_type, bytes),
        _ => ContentBlock::image(media_type, bytes),
    })
}

impl<P: ChatProvider> UserConversations<'_, P> {
    /// Stage an attachment for this authenticated thread. The upload expires
    /// after 24 hours and may be removed earlier by the thread owner.
    pub async fn upload_attachment(
        &self,
        thread: ThreadId,
        name: &str,
        media_type: &str,
        bytes: &[u8],
    ) -> ConversationResult<Attachment> {
        self.thread(thread).await?;
        if name.trim().is_empty()
            || name.len() > 128
            || name
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
            || bytes.is_empty()
            || bytes.len() > MAX_ATTACHMENT_BYTES
            || !supported(media_type, bytes)
        {
            return Err(ConversationError::InvalidAttachment);
        }
        let id = Uuid::new_v4();
        let mut tx = self
            .conversations
            .store
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await?;
        sqlx::query(
            "DELETE FROM rf_ai_attachments WHERE expires_at<=unixepoch()
             AND NOT EXISTS (SELECT 1 FROM rf_ai_attachment_pins WHERE attachment=rf_ai_attachments.id)",
        )
            .execute(&mut *tx)
            .await?;
        let added = sqlx::query(
            "INSERT INTO rf_ai_attachments(id,thread_id,name,media_type,body,expires_at)
             SELECT ?,?,?,?,?,unixepoch()+?
             WHERE (SELECT COUNT(*) FROM rf_ai_attachments WHERE thread_id=?) < ?",
        )
        .bind(id.to_string())
        .bind(thread.to_string())
        .bind(name)
        .bind(media_type)
        .bind(bytes)
        .bind(RETENTION_SECONDS)
        .bind(thread.to_string())
        .bind(THREAD_ATTACHMENTS)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if added != 1 {
            return Err(ConversationError::AttachmentLimit);
        }
        sqlx::query("UPDATE rf_ai_threads SET last_activity=unixepoch() WHERE id=?")
            .bind(thread.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Attachment {
            id,
            name: name.into(),
            media_type: media_type.into(),
            size: bytes.len(),
        })
    }

    pub async fn list_attachments(&self, thread: ThreadId) -> ConversationResult<Vec<Attachment>> {
        self.thread(thread).await?;
        let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT id,name,media_type,length(body) FROM rf_ai_attachments
             WHERE thread_id=? AND (expires_at>unixepoch()
                OR EXISTS (SELECT 1 FROM rf_ai_attachment_pins WHERE attachment=rf_ai_attachments.id))
             ORDER BY rowid",
        )
        .bind(thread.to_string())
        .fetch_all(&self.conversations.store.pool)
        .await?;
        rows.into_iter()
            .map(|(id, name, media_type, size)| {
                Ok(Attachment {
                    id: id
                        .parse()
                        .map_err(|_| ConversationError::InvalidAttachment)?,
                    name,
                    media_type,
                    size: usize::try_from(size)
                        .map_err(|_| ConversationError::InvalidAttachment)?,
                })
            })
            .collect()
    }

    /// Read the original bytes by an owner-scoped reference.
    pub async fn attachment(
        &self,
        thread: ThreadId,
        id: Uuid,
    ) -> ConversationResult<(Attachment, Vec<u8>)> {
        self.thread(thread).await?;
        let (name, media_type, bytes): (String, String, Vec<u8>) = sqlx::query_as(
            "SELECT name,media_type,body FROM rf_ai_attachments
             WHERE id=? AND thread_id=? AND (expires_at>unixepoch()
                OR EXISTS (SELECT 1 FROM rf_ai_attachment_pins WHERE attachment=rf_ai_attachments.id))",
        )
        .bind(id.to_string())
        .bind(thread.to_string())
        .fetch_optional(&self.conversations.store.pool)
        .await?
        .ok_or(ConversationError::NotFound)?;
        Ok((
            Attachment {
                id,
                name,
                media_type,
                size: bytes.len(),
            },
            bytes,
        ))
    }

    pub async fn delete_attachment(&self, thread: ThreadId, id: Uuid) -> ConversationResult<()> {
        self.thread(thread).await?;
        let removed = sqlx::query(
            "DELETE FROM rf_ai_attachments WHERE id=? AND thread_id=?
             AND NOT EXISTS (SELECT 1 FROM rf_ai_attachment_pins WHERE attachment=rf_ai_attachments.id)",
        )
            .bind(id.to_string())
            .bind(thread.to_string())
            .execute(&self.conversations.store.pool)
            .await?
            .rows_affected();
        if removed == 0 {
            self.attachment(thread, id).await?;
            return Err(ConversationError::Busy);
        }
        Ok(())
    }

    pub(super) async fn attachment_blocks(
        &self,
        thread: ThreadId,
        ids: &[Uuid],
    ) -> ConversationResult<Vec<ContentBlock>> {
        if ids.len() > 4
            || ids
                .iter()
                .enumerate()
                .any(|(index, id)| ids[..index].contains(id))
        {
            return Err(ConversationError::AttachmentLimit);
        }
        let mut total = 0;
        let mut blocks = Vec::with_capacity(ids.len());
        for id in ids {
            let (metadata, bytes) = self.attachment(thread, *id).await?;
            total += bytes.len();
            if total > 4 * 1024 * 1024 {
                return Err(ConversationError::AttachmentLimit);
            }
            let media_type = metadata.media_type;
            let block = match media_type.as_str() {
                "text/plain" => ContentBlock::text_document(
                    String::from_utf8(bytes).map_err(|_| ConversationError::InvalidAttachment)?,
                ),
                "application/pdf" => ContentBlock::document(media_type, bytes),
                _ => ContentBlock::image(media_type, bytes),
            };
            blocks.push(block);
        }
        Ok(blocks)
    }
}
