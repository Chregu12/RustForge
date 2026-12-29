//! Native SQL Server helpers built on the TDS facade.

mod migrations;

pub use migrations::{
    SqlServerMigration, SqlServerMigrationError, SqlServerMigrationRecord, SqlServerMigrator,
};

/// Quote a single SQL Server identifier, including a literal closing bracket.
pub fn quote_identifier(name: &str) -> Result<String, String> {
    if name.trim().is_empty() || name.contains('\0') || name.encode_utf16().count() > 128 {
        return Err("SQL Server identifiers must contain 1 to 128 UTF-16 code units".into());
    }
    Ok(format!("[{}]", name.replace(']', "]]")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_single_identifier_without_creating_sql_syntax() {
        assert_eq!(quote_identifier("a].b").unwrap(), "[a]].b]");
        assert!(quote_identifier(" ").is_err());
        assert!(quote_identifier("a\0b").is_err());
        assert!(quote_identifier(&"🦀".repeat(65)).is_err());
    }
}
