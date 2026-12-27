use rf_collections::{collect, Collection};
use serde_json::json;
use std::{any::Any, sync::Arc};

#[test]
fn strict_operations_preserve_types_positions_and_first_occurrence() {
    let values = collect([json!("1"), json!(1), json!(false), json!(1), json!("1")]);
    assert!(values.contains_strict(&json!(false)));
    assert!(values.doesnt_contain_strict(&json!(0)));
    assert_eq!(
        values.clone().duplicates_strict().keys().to_vec(),
        vec![3, 4]
    );
    let distinct = values.unique_strict();
    assert_eq!(
        distinct.to_array(),
        vec![json!("1"), json!(1), json!(false)]
    );
    assert_eq!(
        distinct
            .clone()
            .where_in_strict(Clone::clone, &[json!(1)])
            .all(),
        &[json!(1)]
    );
    assert_eq!(
        distinct
            .clone()
            .where_not_in_strict(Clone::clone, &[json!("1")])
            .all(),
        &[json!(1), json!(false)]
    );
    assert_eq!(
        distinct.where_strict(Clone::clone, json!("1")).all(),
        &[json!("1")]
    );
}

#[test]
fn conditional_transformations_move_values_without_clone_or_partial_eq() {
    struct Item(usize);
    let result = collect([Item(1), Item(2)])
        .r#where(|item| item.0, 2)
        .unless_empty(|input| input.map(|item| Item(item.0 * 2)))
        .unless_not_empty(|_| panic!("input was not empty"));
    assert_eq!(Collection::unwrap(result)[0].0, 4);
    assert_eq!(Collection::unwrap(vec![2, 4]), vec![2, 4]);
    let empty = collect(Vec::<i32>::new());
    assert_eq!(empty.clone().average(), None);
    assert_eq!(
        empty
            .unless_empty(|_| panic!("empty"))
            .unless_not_empty(|_| collect([1, 2]))
            .average(),
        Some(1.5)
    );
}

#[test]
fn dynamic_items_can_be_validated_and_filtered_without_copying() {
    type Item = Arc<dyn Any + Send + Sync>;
    let first = Arc::new(4_u64);
    let input = collect::<Item>([
        first.clone() as Item,
        Arc::new("sensitive") as Item,
        Arc::new(8_u64) as Item,
    ]);
    let error = input.clone().ensure::<u64>().unwrap_err();
    assert_eq!(error.index, 1);
    assert!(!format!("{error:?}").contains("sensitive"));
    let checked = input.where_instance_of::<u64>().ensure::<u64>().unwrap();
    assert_eq!(checked.count(), 2);
    assert!(Arc::ptr_eq(
        &first,
        &checked.all()[0].clone().downcast::<u64>().unwrap()
    ));
    let empty: Collection<Box<dyn Any>> = collect([]);
    assert!(empty.ensure::<String>().is_ok());
}

#[test]
fn indexed_and_keyed_dot_paths_round_trip_without_aliasing_literal_keys() {
    use rf_collections::{data::DataError, KeyedCollection};
    let list = collect([json!({"id": 1}), json!({"more": [true, null]})]);
    let flat = list.clone().dot();
    assert_eq!(flat.get(&"1.more.0".to_owned()), Some(&json!(true)));
    assert_eq!(flat.undot().unwrap(), json!(list.all()));
    let obj = KeyedCollection::new([
        ("name.first".to_owned(), json!("Anne")),
        ("0".to_owned(), json!([])),
    ]);
    let flat = obj.dot();
    assert_eq!(flat.get(&r"name\.first".to_owned()), Some(&json!("Anne")));
    assert_eq!(flat.undot().unwrap(), json!({"name.first":"Anne","0":[]}));
    let dup = collect([("a".to_owned(), json!(1)), ("a".to_owned(), json!(2))]);
    assert_eq!(dup.undot(), Err(DataError::Conflict));
    assert_eq!(
        collect([("foo.0".to_owned(), json!({}))]).undot().unwrap(),
        json!({"foo":[{}]})
    );
}

mod macros {
    rf_collections::collection_macro! {
        pub trait InvoiceMath for u64 {
            fn net(self, discount: u64) -> u64 {
                self.into_iter().sum::<u64>().saturating_sub(discount)
            }
            fn units(self) -> usize {
                self.all().len()
            }
        }
    }
}

#[test]
fn macros_extend_a_collection_with_typed_fluent_operations() {
    use macros::InvoiceMath;
    let costs = collect([100_u64, 120, 370]);
    assert_eq!(costs.clone().units(), 3);
    assert_eq!(costs.net(100), 490);
}
