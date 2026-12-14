#![deny(warnings)]

use rf::prelude::auto_await;

struct Rows;

struct Reader(String);

impl Reader {
    async fn find(&self) -> &str {
        tokio::task::yield_now().await;
        &self.0
    }
}

#[auto_await]
fn borrowed_tail(calls: &std::cell::Cell<u32>) -> String {
    let reader = Reader("local".into());
    format!(
        "{}:{}",
        reader.find(),
        Reader({
            calls.set(calls.get() + 1);
            "temporary".into()
        })
        .find()
    )
}

#[tokio::test]
async fn tail_expression_can_borrow_a_local_and_evaluates_temporaries_once() {
    let calls = std::cell::Cell::new(0);
    assert_eq!(borrowed_tail(&calls).await, "local:temporary");
    assert_eq!(calls.get(), 1);
}

impl Rows {
    async fn find(id: u32) -> Result<u32, &'static str> {
        (id > 0).then_some(id + 1).ok_or("invalid row")
    }
}

#[auto_await]
fn implicit_format(id: u32) -> Result<String, &'static str> {
    Ok(format!(
        "{id}:{}:{named}",
        Rows::find(id)?,
        named = Rows::find(8)?,
    ))
}

#[auto_await]
async fn mixed_format(id: u32) -> Result<String, &'static str> {
    Ok(::std::format!(
        "{explicit}:{implicit}",
        explicit = Rows::find(id).await?,
        implicit = Rows::find(Rows::find(id)?).await?,
    ))
}

#[auto_await]
fn format_sync_only() -> String {
    fn label() -> &'static str {
        "sync"
    }

    format!("mode={}", label())
}

#[auto_await]
async fn explicit_block(id: u32) -> Result<String, &'static str> {
    let row = {
        let id = Rows::find(id)?;
        Rows::find(id)
    }
    .await?;
    let from_closure = |rows: &[u32]| format!("{}", rows.first().unwrap());
    Ok(from_closure(&[row]))
}

#[tokio::test]
async fn format_arguments_resolve_and_propagate_errors() {
    assert_eq!(implicit_format(1).await, Ok("1:2:9".to_owned()));
    assert_eq!(implicit_format(0).await, Err("invalid row"));
    assert_eq!(mixed_format(1).await, Ok("2:3".to_owned()));
    assert_eq!(mixed_format(0).await, Err("invalid row"));
    assert_eq!(format_sync_only(), "mode=sync");
}

#[tokio::test]
async fn explicit_block_await_resolves_statements_and_preserves_sync_closures() {
    assert_eq!(explicit_block(1).await, Ok("3".to_owned()));
    assert_eq!(explicit_block(0).await, Err("invalid row"));
}

#[auto_await]
fn check_row(id: u32) -> Result<(), &'static str> {
    assert!(Rows::find(id)? > id);
    std::assert_eq!(Rows::find(id)?, id + 1, "{}", Rows::find(id)?);
    assert_ne!(Rows::find(id).await?, id);
    Ok(())
}

#[tokio::test]
async fn assertion_operands_can_be_implicit_or_explicit() {
    assert_eq!(check_row(1).await, Ok(()));
    assert_eq!(check_row(0).await, Err("invalid row"));
}

#[auto_await]
fn json_payload(id: u32) -> Result<serde_json::Value, &'static str> {
    macro_rules! opaque {
        (Rows::find($id:literal)) => {
            $id
        };
    }

    let computed_key = "chosen";
    Ok(serde_json::json!({
        "rows": [{ "implicit": Rows::find(id)? }, Rows::find(5).await?, null],
        (computed_key): {
            "nested": rf::prelude::serde_json::json!([true, Rows::find(Rows::find(id)?)?]),
        },
        "opaque": opaque!(Rows::find(99)),
    }))
}

#[auto_await]
fn json_rust_expressions() -> serde_json::Value {
    fn identity(value: usize) -> usize {
        value
    }

    serde_json::json!({
        "native_array": serde_json::json!([1, 2].len()),
        "native_block": ({ let value = 3; identity(value) }),
    })
}

#[tokio::test]
async fn json_values_support_implicit_and_explicit_awaits_in_nested_structures() {
    assert_eq!(
        json_payload(1).await,
        Ok(serde_json::json!({
            "rows": [{ "implicit": 2 }, 6, null],
            "chosen": { "nested": [true, 3] },
            "opaque": 99,
        }))
    );
    assert_eq!(json_payload(0).await, Err("invalid row"));
    assert_eq!(
        json_rust_expressions(),
        serde_json::json!({ "native_array": 2, "native_block": 3 })
    );
}
