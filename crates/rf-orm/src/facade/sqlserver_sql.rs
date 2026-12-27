//! Translate positional placeholders outside SQL Server's literals, quoted
//! identifiers, and comments.

use std::fmt::Write;

pub(super) fn prepare(sql: &str) -> Result<(String, usize), &'static str> {
    let bytes = sql.as_bytes();
    let mut output = String::with_capacity(sql.len());
    let mut count = 0;
    let mut native_parameter = false;
    let mut index = 0;
    let mut start = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' | b'"' | b'[' => index = delimited(bytes, index),
            b'-' if bytes[index..].starts_with(b"--") => {
                index = sql[index..]
                    .find(['\n', '\r'])
                    .map_or(bytes.len(), |at| index + at);
            }
            b'/' if bytes[index..].starts_with(b"/*") => index = block_comment(bytes, index + 2),
            b'@' if bytes.get(index.wrapping_sub(1)) != Some(&b'@')
                && matches!(bytes.get(index + 1), Some(b'p' | b'P'))
                && bytes.get(index + 2).is_some_and(u8::is_ascii_digit) =>
            {
                let mut end = index + 3;
                while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                    end += 1;
                }
                native_parameter |= bytes.get(end).is_none_or(|byte| {
                    byte.is_ascii()
                        && !byte.is_ascii_alphanumeric()
                        && !matches!(byte, b'_' | b'$' | b'@' | b'#')
                });
                index = end;
            }
            b'?' => {
                output.push_str(&sql[start..index]);
                count += 1;
                let _ = write!(output, "@P{count}");
                index += 1;
                start = index;
            }
            _ => index += 1,
        }
    }
    output.push_str(&sql[start..]);
    if native_parameter && count != 0 {
        return Err("SQL Server statements cannot mix positional ? and native @P parameters");
    }
    Ok((output, count))
}

fn delimited(bytes: &[u8], start: usize) -> usize {
    let end = if bytes[start] == b'[' {
        b']'
    } else {
        bytes[start]
    };
    let mut index = start + 1;
    while index < bytes.len() {
        if bytes[index] == end {
            index += 1;
            if bytes.get(index) != Some(&end) {
                break;
            }
        }
        index += 1;
    }
    index
}

fn block_comment(bytes: &[u8], mut index: usize) -> usize {
    let mut depth = 1;
    while index < bytes.len() {
        let suffix = &bytes[index..];
        if suffix.starts_with(b"/*") {
            depth += 1;
            index += 2;
        } else if suffix.starts_with(b"*/") {
            depth -= 1;
            index += 2;
            if depth == 0 {
                break;
            }
        } else {
            index += 1;
        }
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_only_unquoted_placeholders() {
        let sql = "SELECT '?', N'a''?', [a]]?], \"?\", ? /* outer /* inner ? */ ? */\n-- ?\nWHERE Zürich = ?";
        let expected = "SELECT '?', N'a''?', [a]]?], \"?\", @P1 /* outer /* inner ? */ ? */\n-- ?\nWHERE Zürich = @P2";
        assert_eq!(prepare(sql), Ok((expected.into(), 2)));
        assert_eq!(
            prepare("SELECT @P1, @P2"),
            Ok(("SELECT @P1, @P2".into(), 0))
        );
    }

    #[test]
    fn positional_parameters_cannot_alias_native_parameters() {
        assert!(prepare("SELECT ?, @p1").is_err());
        assert_eq!(
            prepare("SELECT ?, @P1name, '@P2', [@P3], ? -- @P4"),
            Ok(("SELECT @P1, @P1name, '@P2', [@P3], @P2 -- @P4".into(), 2))
        );
    }
}
