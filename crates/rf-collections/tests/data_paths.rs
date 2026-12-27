use rf_collections::{collect, data::*};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[test]
fn wildcards_edge_selectors_and_escaped_names() {
    let value = json!({"groups":[{"items":[{"id":1},{"id":2}]},{"items":[{},{"id":4}]}],"a.b":"literal","a":{"b":"nested"},"*":true});
    assert_eq!(get(&value, "a.b"), Some(&json!("literal")));
    assert_eq!(data_get(&value, "a.b"), Some(json!("nested")));
    assert_eq!(data_get(&value, r"a\.b"), Some(json!("literal")));
    assert_eq!(data_get(&value, r"\*"), Some(json!(true)));
    assert_eq!(
        data_get(&value, "groups.*.items.*.id"),
        Some(json!([1, 2, null, 4]))
    );
    assert_eq!(
        data_get(&value, "groups.{first}.items.{last}.id"),
        Some(json!(2))
    );
    assert_eq!(data_get(&value, "groups.0.items.99.id"), None);
    assert_eq!(data_get(&json!([]), "{last}"), None);
}

#[test]
fn updates_are_bounded_atomic_and_preserve_present_nulls() {
    let mut value = json!({"x":[{"state":null},{}]});
    data_fill(&mut value, "x.*.state", "ready").unwrap();
    assert_eq!(value, json!({"x":[{"state":null},{"state":"ready"}]}));
    data_set(&mut value, "x.*.index.0.enabled", true).unwrap();
    data_forget(&mut value, "x.*.state").unwrap();
    assert_eq!(
        data_get(&value, "x.*.index.0.enabled"),
        Some(json!([true, true]))
    );
    data_forget(&mut value, "x.{last}").unwrap();
    assert_eq!(value["x"].as_array().unwrap().len(), 1);
    let mut wrong = json!({"a":[{},9]});
    let copy = wrong.clone();
    assert_eq!(data_set(&mut wrong, "a.*.x", 1), Err(DataError::WrongType));
    assert_eq!(wrong, copy);
    assert_eq!(
        data_set(&mut wrong, "a.4294967295", 0),
        Err(DataError::Limit)
    );
    assert_eq!(
        data_set(&mut wrong, &"a.".repeat(70), 0),
        Err(DataError::Limit)
    );
    assert_eq!(
        data_set(&mut wrong, r"bad\", 0),
        Err(DataError::InvalidPath)
    );
    assert_eq!(wrong, copy);
}

#[test]
fn flatten_unflatten_round_trip_and_ambiguous_inputs() {
    for value in [
        json!({}),
        json!([]),
        Value::Null,
        json!("x"),
        json!({"":{}, "a.b":{"*":[1,2]},"0":7,"$":0,r"\":{"empty":[]}}),
        json!([{"":1,"{last}":4},{"name":"Grüezi"}]),
        json!({"x.":{"id":1,"":2}}),
    ] {
        let flat = dot(&value);
        assert_eq!(undot(&flat).unwrap(), value, "{flat:?}");
    }
    assert_eq!(
        undot(&BTreeMap::from([
            ("a".to_owned(), Value::Null),
            ("a.b".to_owned(), json!(1))
        ])),
        Err(DataError::Conflict)
    );
}

#[test]
fn collections_distinguish_recursive_merge_from_overlay() {
    let rows = collect([
        json!({"profile":{"id":1},"items":[1,2]}),
        json!({"profile":{"id":2},"items":[4]}),
    ]);
    assert_eq!(
        rows.clone().pluck_path("profile.id").all(),
        &[json!(1), json!(2)]
    );
    assert_eq!(
        rows.clone().select(&["items"]).value("items.0"),
        Some(json!(1))
    );
    assert_eq!(
        rows.clone().merge_recursive(),
        json!({"profile":{"id":[1,2]},"items":[1,2,4]})
    );
    assert_eq!(
        rows.replace_recursive(),
        json!({"profile":{"id":2},"items":[4,2]})
    );
}
