//! Adapt the facade's positional parameters to PostgreSQL, leaving SQL text
//! inside literals, identifiers and comments alone. SQL fragments must still
//! come from the application. This does not validate or sanitize raw SQL.

fn initial(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || !c.is_ascii()
}

fn identifier(c: u8) -> bool {
    initial(c) || c.is_ascii_digit() || c == b'$'
}

fn quote_end(bytes: &[u8], start: usize) -> usize {
    let delimiter = bytes[start];
    let escapes = delimiter == b'\''
        && start > 0
        && matches!(bytes[start - 1], b'e' | b'E')
        && (start == 1 || !identifier(bytes[start - 2]));
    let mut i = start + 1;
    while i < bytes.len() {
        if escapes && bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if bytes[i] == delimiter {
            i += 1;
            if bytes.get(i) != Some(&delimiter) {
                break;
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    i
}

fn dollar_end(sql: &str, start: usize) -> Option<usize> {
    let rest = &sql[start + 1..];
    for (n, b) in rest.bytes().enumerate() {
        if b == b'$' {
            let end = start + n + 2;
            let tag = &sql[start..end];
            return Some(
                sql[end..]
                    .find(tag)
                    .map_or(sql.len(), |pos| end + pos + tag.len()),
            );
        }
        if !(initial(b) || n > 0 && b.is_ascii_digit()) {
            break;
        }
    }
    None
}

fn block_comment_end(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 1;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if bytes[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                break;
            }
        } else {
            i += 1;
        }
    }
    i
}

pub(super) fn prepare(sql: &str, insert: bool) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 16);
    let mut n = 0;
    let mut i = 0;
    let mut statement_end = 0;
    let mut depth = 0usize;
    let mut returning = false;
    while i < bytes.len() {
        let start = i;
        let mut suffix = false;
        let current = bytes[i];
        let next = bytes.get(i + 1).copied();
        match (current, next) {
            (b'\'' | b'"', _) => i = quote_end(bytes, i),
            (b'$', _) => i = dollar_end(sql, i).unwrap_or(i + 1),
            (b'-', Some(b'-')) => {
                suffix = true;
                i = sql[i..].find(['\n', '\r']).map_or(sql.len(), |pos| i + pos);
            }
            (b'/', Some(b'*')) => {
                suffix = true;
                i = block_comment_end(bytes, i + 2);
            }
            (b'?', Some(b'?')) => {
                i += 2;
                out.push('?');
                statement_end = out.len();
                continue;
            }
            (b'?', Some(b'|' | b'&')) | (b'@', Some(b'?')) => i += 2,
            (b'?', _) => {
                i += 1;
                n += 1;
                out.push('$');
                out.push_str(&n.to_string());
                statement_end = out.len();
                continue;
            }
            (b'(', _) => {
                depth += 1;
                i += 1;
            }
            (b')', _) => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            (c, _) if initial(c) => {
                i += 1;
                while i < bytes.len() && identifier(bytes[i]) {
                    i += 1;
                }
                returning |= depth == 0 && sql[start..i].eq_ignore_ascii_case("returning");
            }
            (c, _) => {
                suffix = c.is_ascii_whitespace() || c == b';';
                i += 1;
            }
        }
        out.push_str(&sql[start..i]);
        if !suffix {
            statement_end = out.len();
        }
    }
    if insert && !returning && statement_end != 0 {
        out.insert_str(statement_end, " RETURNING id");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::prepare;

    #[test]
    fn preserve_quoted_values_comments_and_json_operators() {
        let sql = r#"SELECT "why?", "b""?", E'a\'?a', $$?$$, $in_2$üe?$in_2$, ?
            /* ? /* ? */ */ -- ?
            FROM "table?" WHERE col ?? ? AND x ?& ARRAY['?'] AND y ?| ? AND z @? ?"#;
        let expected = r#"SELECT "why?", "b""?", E'a\'?a', $$?$$, $in_2$üe?$in_2$, $1
            /* ? /* ? */ */ -- ?
            FROM "table?" WHERE col ? $2 AND x ?& ARRAY['?'] AND y ?| $3 AND z @? $4"#;
        assert_eq!(prepare(sql, false), expected);
    }

    #[test]
    fn append_id_before_comments_and_semicolon_only_for_the_outer_insert() {
        assert_eq!(
            prepare("WITH a AS (DELETE FROM src RETURNING *) INSERT INTO tgt VALUES ('returning',?); -- ?",true),
            "WITH a AS (DELETE FROM src RETURNING *) INSERT INTO tgt VALUES ('returning',$1) RETURNING id; -- ?"
        );
        assert_eq!(
            prepare("INSERT INTO tgt VALUES (?) ReTuRniNg id", true),
            "INSERT INTO tgt VALUES ($1) ReTuRniNg id"
        );
    }
}
