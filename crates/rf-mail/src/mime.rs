//! Shared MIME rendering for the file, SMTP, and sendmail transports.

use crate::{Address, Mail, MailBody, MailError};
use lettre::{
    message::{header::ContentType, Attachment as MimeAttachment, Mailbox, MultiPart, SinglePart},
    Message,
};

pub(crate) fn validate_headers(mail: &Mail) -> Result<(), String> {
    if mail.subject.chars().any(char::is_control) {
        return Err("Subject contains a control character".into());
    }
    let addresses = std::iter::once(&mail.from)
        .chain(&mail.to)
        .chain(&mail.cc)
        .chain(&mail.bcc)
        .chain(mail.reply_to.iter());
    for address in addresses {
        address.validate()?;
    }

    for attachment in &mail.attachments {
        let filename = &attachment.filename;
        if filename.trim().is_empty()
            || filename.chars().any(char::is_control)
            || filename.contains(['/', '\\'])
            || matches!(filename.as_str(), "." | "..")
        {
            return Err("Invalid attachment filename".into());
        }
        if attachment.content_type.chars().any(char::is_control)
            || ContentType::parse(&attachment.content_type).is_err()
        {
            return Err("Invalid attachment content type".into());
        }
    }
    Ok(())
}

pub(crate) fn render(mail: &Mail, keep_bcc: bool) -> Result<Message, MailError> {
    mail.validate().map_err(MailError::InvalidMessage)?;

    let mut builder = Message::builder()
        .from(mailbox(&mail.from)?)
        .subject(&mail.subject)
        .message_id(Some(message_id(&mail.id)));
    for address in &mail.to {
        builder = builder.to(mailbox(address)?);
    }
    for address in &mail.cc {
        builder = builder.cc(mailbox(address)?);
    }
    for address in &mail.bcc {
        builder = builder.bcc(mailbox(address)?);
    }
    if let Some(address) = &mail.reply_to {
        builder = builder.reply_to(mailbox(address)?);
    }
    if keep_bcc {
        builder = builder.keep_bcc();
    }

    if mail.attachments.is_empty() {
        return match &mail.body {
            MailBody::Text(body) => Ok(builder.singlepart(SinglePart::plain(body.clone()))?),
            MailBody::Html(body) => Ok(builder.singlepart(SinglePart::html(body.clone()))?),
            MailBody::Both { html, text } => Ok(builder.multipart(alternative(text, html))?),
        };
    }

    let mut mixed = match &mail.body {
        MailBody::Text(body) => MultiPart::mixed().singlepart(SinglePart::plain(body.clone())),
        MailBody::Html(body) => MultiPart::mixed().singlepart(SinglePart::html(body.clone())),
        MailBody::Both { html, text } => MultiPart::mixed().multipart(alternative(text, html)),
    };
    for attachment in &mail.attachments {
        let content_type = ContentType::parse(&attachment.content_type)
            .map_err(|_| MailError::InvalidMessage("Invalid attachment content type".into()))?;
        mixed = mixed.singlepart(
            MimeAttachment::new(attachment.filename.clone())
                .body(attachment.data.clone(), content_type),
        );
    }

    Ok(builder.multipart(mixed)?)
}

fn mailbox(address: &Address) -> Result<Mailbox, MailError> {
    let name = address.name.clone().filter(|name| !name.trim().is_empty());
    Ok(Mailbox::new(name, address.email.parse()?))
}

fn alternative(text: &str, html: &str) -> MultiPart {
    MultiPart::alternative_plain_html(text.to_owned(), html.to_owned())
}

fn message_id(id: &str) -> String {
    if !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        format!("<{id}@rustforge>")
    } else {
        format!("<{}@rustforge>", uuid::Uuid::new_v4())
    }
}

#[cfg(test)]
mod tests {
    use crate::{Address, MailBuilder, MailError};

    #[test]
    fn mail_builder_rejects_invalid_addresses_and_unsafe_header_fields() {
        let draft = || {
            MailBuilder::new()
                .from("sender@example.test")
                .to("recipient@example.test")
                .subject("A subject")
                .text("body")
        };
        for draft in [
            draft().from("sender@example.test\r\nBcc: hostile@example.test"),
            draft().to("not-an-address"),
            draft().cc(Address::with_name(
                "with-name@example.test",
                "Unsafe\r\nName",
            )),
            draft().reply_to("invalid.example.test"),
            draft().subject("Invalid\r\nX-Test: injected"),
            draft().attach_data(vec![1], "../invalid.bin", "application/octet-stream"),
            draft().attach_data(vec![1], "invalid\0.bin", "application/octet-stream"),
            draft().attach_data(
                vec![1],
                "name.bin",
                "application/octet-stream\r\nX-Test: bad",
            ),
            draft().attach_data(vec![1], "name.bin", "not-a-mime-type"),
        ] {
            assert!(matches!(draft.build(), Err(MailError::InvalidMessage(_))));
        }
    }
}
