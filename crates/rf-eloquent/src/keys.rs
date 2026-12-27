//! Normalize integer relationship parameters before preparing a statement.
//! PostgreSQL can reuse the parameter types from an earlier query with the
//! same SQL. Sending a different binary width for that query fails at bind.

use sea_orm::{ColumnTrait, ColumnType, DbErr, Value};

pub(crate) fn binding(column: impl ColumnTrait, value: Value) -> Result<Value, DbErr> {
    let number = match value {
        Value::TinyInt(Some(n)) => i128::from(n),
        Value::SmallInt(Some(n)) => i128::from(n),
        Value::Int(Some(n)) => i128::from(n),
        Value::BigInt(Some(n)) => i128::from(n),
        Value::TinyUnsigned(Some(n)) => i128::from(n),
        Value::SmallUnsigned(Some(n)) => i128::from(n),
        Value::Unsigned(Some(n)) => i128::from(n),
        Value::BigUnsigned(Some(n)) => i128::from(n),
        other => return Ok(other),
    };
    let overflow = |_| DbErr::Custom("Relationship ID is outside the column range".into());
    match column.def().get_column_type() {
        ColumnType::TinyInteger => i8::try_from(number).map(Value::from).map_err(overflow),
        ColumnType::SmallInteger => i16::try_from(number).map(Value::from).map_err(overflow),
        ColumnType::Integer => i32::try_from(number).map(Value::from).map_err(overflow),
        ColumnType::BigInteger => i64::try_from(number).map(Value::from).map_err(overflow),
        ColumnType::TinyUnsigned => u8::try_from(number).map(Value::from).map_err(overflow),
        ColumnType::SmallUnsigned => u16::try_from(number).map(Value::from).map_err(overflow),
        ColumnType::Unsigned => u32::try_from(number).map(Value::from).map_err(overflow),
        ColumnType::BigUnsigned => u64::try_from(number).map(Value::from).map_err(overflow),
        _ => Ok(value),
    }
}

pub(crate) fn bindings<T: Clone + Into<Value>>(
    column: impl ColumnTrait,
    keys: &[T],
) -> Result<Vec<Value>, DbErr> {
    keys.iter()
        .cloned()
        .map(|key| binding(column, key.into()))
        .collect()
}
