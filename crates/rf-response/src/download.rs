//! Helpers for regular file downloads and generated attachment streams.

use bytes::Bytes;
use futures::{stream, Stream};
use std::{fmt::Write, io, path::Path};
use tokio::{fs::File, io::AsyncReadExt};

const CHUNK: usize = 64 * 1024;

// RFC 6266 and RFC 8187. Use a conservative ASCII fallback so older clients
// cannot interpret an escape as a path separator or start a new parameter.
pub(crate) fn disposition(filename: &str) -> Option<String> {
    if filename
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    {
        return None;
    }
    let name = filename
        .rsplit(['/', '\\'])
        .next()?
        .trim()
        .trim_end_matches(['.', ' ']);
    if name.is_empty() || name.len() > 255 {
        return None;
    }
    let mut filename = name.replace([':', '*', '?', '"', '<', '>', '|'], "_");
    let stem = filename.split('.').next()?.trim_end().to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|port| matches!(port.as_bytes(), [b'1'..=b'9']))
    {
        filename.insert(0, '_');
    }
    let fallback: String = filename
        .chars()
        .map(|c| if c.is_ascii() && c != '%' { c } else { '_' })
        .collect();
    let mut value = format!("attachment; filename=\"{fallback}\"");
    if filename != fallback {
        value.push_str("; filename*=UTF-8''");
        for byte in filename.bytes() {
            if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
                value.push(byte as char);
            } else {
                write!(value, "%{byte:02X}").ok()?;
            }
        }
    }
    Some(value)
}

pub(crate) fn open_sync(path: &Path) -> Option<(File, u64)> {
    // Avoid opening special devices and FIFOs. The caller is responsible for
    // resolving the authorized path within the application's storage root.
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    meta.is_file().then(|| (File::from_std(file), meta.len()))
}

pub(crate) async fn open(path: &Path) -> Option<(File, u64)> {
    if !tokio::fs::metadata(path).await.ok()?.is_file() {
        return None;
    }
    let file = File::open(path).await.ok()?;
    let meta = file.metadata().await.ok()?;
    meta.is_file().then_some((file, meta.len()))
}

/// Read at most the length observed on the open handle. A shorter file must
/// signal a body failure so a partial transfer cannot count as a success.
pub(crate) fn chunks(mut file: File, length: u64) -> impl Stream<Item = io::Result<Bytes>> + Send {
    file.set_max_buf_size(CHUNK);
    stream::try_unfold((file, length), |(mut file, left)| async move {
        if left == 0 {
            return Ok(None);
        }
        let count = left.min(CHUNK as u64);
        let mut buffer = vec![0; count as usize];
        file.read_exact(&mut buffer).await?;
        Ok(Some((Bytes::from(buffer), (file, left - count))))
    })
}

#[cfg(test)]
mod tests {
    use super::disposition;

    #[test]
    fn attachment_names_cannot_change_the_directory_or_inject_parameters() {
        for bad in [
            "",
            "  ",
            ".",
            "..",
            "../",
            "a\r\nX-Header: unsafe",
            "nul\0byte",
            "a\u{202e}txt",
            &"x".repeat(256),
        ] {
            assert_eq!(disposition(bad), None);
        }
        for (name, expected) in [
            (r"C:\private\data\file.txt", "file.txt"),
            ("../../etc/logfile", "logfile"),
            ("lpt1.txt", "_lpt1.txt"),
            ("con", "_con"),
            ("quoted\";key=.csv  ", "quoted_;key=.csv"),
        ] {
            assert_eq!(
                disposition(name).unwrap(),
                format!("attachment; filename=\"{expected}\"")
            );
        }
        assert_eq!(
            disposition("Zürich 10%.csv").unwrap(),
            "attachment; filename=\"Z_rich 10_.csv\"; filename*=UTF-8''Z%C3%BCrich%2010%25.csv",
        );
    }
}
