//! Backend-specific SQL operations. Only the explicitly raw methods accept
//! SQL fragments. The date helpers bind values and quote field names.

use sea_orm::{
    sea_query::{Alias, Expr, ExprTrait, JoinType, SelectStatement},
    DbBackend, DbErr, Order,
};

pub(super) fn identifier(column: &str) -> Expr {
    match column.split_once('.') {
        Some((table, column)) => Expr::col((Alias::new(table), Alias::new(column))),
        None => Expr::col(Alias::new(column)),
    }
}

// Do not inject an operator into SQL. An unknown operator fails closed.
pub(super) fn comparison(left: Expr, operation: &str, right: Expr) -> Expr {
    match operation.trim() {
        "=" | "==" => left.eq(right),
        "!=" | "<>" => left.ne(right),
        "<" => left.lt(right),
        "<=" => left.lte(right),
        ">" => left.gt(right),
        ">=" => left.gte(right),
        _ => Expr::val(false),
    }
}

pub(super) fn date_part(backend: DbBackend, column: &str, part: &str, value: i32) -> Expr {
    let sql = match (backend, part) {
        (DbBackend::Postgres, "month") => "EXTRACT(MONTH FROM $1)",
        (DbBackend::Postgres, "day") => "EXTRACT(DAY FROM $1)",
        (DbBackend::Postgres, "year") => "EXTRACT(YEAR FROM $1)",
        (DbBackend::Sqlite, "month") => "CAST(strftime('%m', ?) AS INTEGER)",
        (DbBackend::Sqlite, "day") => "CAST(strftime('%d', ?) AS INTEGER)",
        (DbBackend::Sqlite, "year") => "CAST(strftime('%Y', ?) AS INTEGER)",
        (DbBackend::MySql, "month") => "MONTH(?)",
        (DbBackend::MySql, "day") => "DAY(?)",
        (DbBackend::MySql, "year") => "YEAR(?)",
        _ => unreachable!("only year, month and day are extracted"),
    };
    Expr::cust_with_expr(sql, identifier(column)).eq(value)
}

pub(super) fn date_value(backend: DbBackend, column: &str, part: &str, value: &str) -> Expr {
    let column = identifier(column);
    let value = Expr::val(value.to_owned());
    match (backend, part) {
        (DbBackend::Postgres, "date") => Expr::cust_with_expr("CAST($1 AS DATE)", column)
            .eq(Expr::cust_with_expr("CAST($1 AS DATE)", value)),
        (DbBackend::Postgres, "time") => Expr::cust_with_expr("CAST($1 AS TIME)", column)
            .eq(Expr::cust_with_expr("CAST($1 AS TIME)", value)),
        (_, "date") => Expr::cust_with_expr("DATE(?)", column).eq(value),
        (_, "time") => Expr::cust_with_expr("TIME(?)", column).eq(value),
        _ => unreachable!("only date and time are compared"),
    }
}

pub(super) fn order_expr(sql: &str) -> (&str, Order) {
    let sql = sql.trim();
    if let Some((expr, tail)) = sql.rsplit_once(char::is_whitespace) {
        if tail.eq_ignore_ascii_case("desc") {
            return (expr.trim_end(), Order::Desc);
        }
        if tail.eq_ignore_ascii_case("asc") {
            return (expr.trim_end(), Order::Asc);
        }
    }
    (sql, Order::Asc)
}

pub(super) fn join_clause(query: &mut SelectStatement, clause: &str) -> Result<(), DbErr> {
    fn invalid() -> DbErr {
        DbErr::Custom("expected JOIN table [AS alias] ON condition".into())
    }
    let mut remaining = clause.trim();
    let mut next = || {
        let (token, rest) = remaining
            .split_once(char::is_whitespace)
            .ok_or_else(invalid)?;
        remaining = rest.trim_start();
        Ok::<_, DbErr>(token)
    };
    let kind = match next()?.to_ascii_uppercase().as_str() {
        "JOIN" => JoinType::Join,
        direction @ ("INNER" | "LEFT" | "RIGHT" | "FULL") => {
            let mut join = next()?;
            if direction != "INNER" && join.eq_ignore_ascii_case("outer") {
                join = next()?;
            }
            if !join.eq_ignore_ascii_case("join") {
                return Err(invalid());
            }
            match direction {
                "INNER" => JoinType::InnerJoin,
                "LEFT" => JoinType::LeftJoin,
                "RIGHT" => JoinType::RightJoin,
                _ => JoinType::FullOuterJoin,
            }
        }
        _ => return Err(invalid()),
    };
    let table = next()?;
    let mut on = next()?;
    let alias = if on.eq_ignore_ascii_case("on") {
        None
    } else {
        let alias = if on.eq_ignore_ascii_case("as") {
            next()?
        } else {
            on
        };
        on = next()?;
        Some(alias)
    };
    if !on.eq_ignore_ascii_case("on") {
        return Err(invalid());
    }
    // Recover the original condition preserving spaces inside string literals.
    if remaining.is_empty() {
        return Err(invalid());
    }
    let condition = Expr::cust(remaining.to_owned());
    let table = Alias::new(table);
    if let Some(alias) = alias {
        query.join_as(kind, table, Alias::new(alias), condition);
    } else {
        query.join(kind, table, condition);
    }
    Ok(())
}
