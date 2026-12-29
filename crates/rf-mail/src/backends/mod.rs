//! Email backend implementations

pub mod file;
pub mod log;
pub mod memory;
pub mod mock;
mod pool;
pub mod sendmail;
pub mod smtp;

// Phase 19: Production mail drivers
#[cfg(feature = "postmark")]
pub mod postmark;

#[cfg(feature = "mailgun")]
pub mod mailgun;

#[cfg(feature = "sendgrid")]
pub mod sendgrid;

#[cfg(feature = "ses")]
pub mod ses;

pub use file::FileMailer;
pub use log::LogMailer;
pub use memory::MemoryMailer;
pub use mock::MockMailer;
pub use pool::TransportPool;
pub use sendmail::SendmailMailer;
pub use smtp::{SmtpConfig, SmtpMailer};

#[cfg(feature = "postmark")]
pub use postmark::{PostmarkConfig, PostmarkMailer};

#[cfg(feature = "mailgun")]
pub use mailgun::{MailgunConfig, MailgunMailer, MailgunRegion};

#[cfg(feature = "sendgrid")]
pub use sendgrid::{SendGridConfig, SendGridMailer};

#[cfg(feature = "ses")]
pub use ses::{SesConfig, SesMailer};

#[cfg(any(
    feature = "mailgun",
    feature = "postmark",
    feature = "sendgrid",
    feature = "ses"
))]
fn check_api_status(provider: &str, status: reqwest::StatusCode) -> crate::MailResult<()> {
    if status.is_success() {
        Ok(())
    } else {
        Err(crate::MailError::SendFailed(format!(
            "{provider} HTTP status {status}"
        )))
    }
}

#[cfg(any(feature = "mailgun", feature = "postmark", feature = "ses"))]
async fn read_api_response(
    provider: &str,
    mut response: reqwest::Response,
) -> crate::MailResult<String> {
    check_api_status(provider, response.status())?;
    const LIMIT: usize = 64 * 1024;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| crate::MailError::SendFailed(format!("Could not read {provider} response")))?
    {
        if chunk.len() > LIMIT - body.len() {
            return Err(crate::MailError::SendFailed(format!(
                "{provider} response exceeds size limit"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body)
        .map_err(|_| crate::MailError::SendFailed(format!("Invalid {provider} response")))
}
