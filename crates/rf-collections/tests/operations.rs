use rf_collections::{
    collect, collect_lazy,
    CardinalityError::{Empty, LengthMismatch, Multiple},
    Collection, KeyedCollection,
};
use std::time::Instant;

#[test]
fn failures_and_pipeline_operations_preserve_types() {
    let mut rows = collect(1..=4);
    assert_eq!(rows.sole(), Err(Multiple));
    assert_eq!(rows.sole_where(|i| *i == 3), Ok(&3));
    assert_eq!(rows.sole_where(|i| *i > 9), Err(Empty));
    assert_eq!(rows.search(|n| *n == 3), Some(2));
    assert_eq!(rows.before(|v| *v == 1), None);
    assert_eq!(rows.after(|v| *v == 2), Some(&3));
    assert_eq!(rows.percentage(|i| *i % 2 == 0, 2), Some(50.0));
    assert_eq!(rows.pull(1), Some(2));
    assert_eq!(rows.put(99, 2).unwrap_err(), 2);
    rows.put(3, 5).unwrap().transform(|n| *n *= 2);
    assert_eq!(rows, [2, 6, 8, 10].to_vec());
    assert_eq!(
        rows.clone().where_between(|v| *v, 3..=8).sort_desc(),
        vec![8, 6]
    );
    assert_eq!(rows.clone().where_not_between(|v| *v, 3..=8), vec![2, 10]);
    assert_eq!(
        rows.reduce_spread((0, 0), |count, sum, n| (count + 1, sum + n)),
        (4, 26)
    );
    let pairs = Collection::times(2, |n| n).cross_join(&["a", "b"]);
    assert_eq!(
        pairs.map_spread(|i, s| format!("{s}{i}")),
        vec![
            "a1".to_string(),
            "b1".to_string(),
            "a2".to_string(),
            "b2".to_string()
        ]
    );
    let maybe = collect([None, Some(1), Some(2)]);
    assert_eq!(maybe.clone().where_null(|n| *n), vec![None]);
    assert_eq!(maybe.where_not_null(|n| *n).flatten(), vec![1, 2]);
    let source = Collection::range(7, 4);
    assert_eq!(
        Collection::<i64>::from_json(&source.to_json().unwrap()).unwrap(),
        source
    );
    assert_eq!(source, vec![7, 6, 5, 4]);
    assert_eq!(
        collect([1, 2]).try_map(|v| if v == 2 { Err("bad value") } else { Ok(v) }),
        Err("bad value")
    );
}

#[test]
fn positional_groups_differ_from_sets_and_keep_duplicate_keys() {
    let data = collect(["a", "a", "b", "a", "b", "b", "b"]);
    assert_eq!(
        data.clone().duplicates().into_iter().collect::<Vec<_>>(),
        [(1, "a"), (3, "a"), (4, "b"), (5, "b"), (6, "b")]
    );
    let lengths = data.chunk_by(|s| *s).map(|g| g.count());
    assert_eq!(lengths, vec![2, 1, 1, 3]);
    assert_eq!(
        collect(1..=10)
            .split(3)
            .iter()
            .map(Collection::count)
            .collect::<Vec<_>>(),
        [4, 3, 3]
    );
    assert_eq!(
        collect(1..=10)
            .split_in(3)
            .iter()
            .map(Collection::count)
            .collect::<Vec<_>>(),
        [4, 4, 2]
    );
    assert_eq!(collect(1..=5).stride(2.try_into().unwrap(), 1), vec![2, 4]);
    assert!(collect([1]).for_page(usize::MAX, usize::MAX).is_empty());
    assert_eq!(collect(0..5).slice(1, Some(usize::MAX)), vec![1, 2, 3, 4]);
    assert_eq!(collect(0..5).splice(1, usize::MAX, vec![9]), vec![0, 9]);
    assert_eq!(
        collect([1, 2, 2, 3]).intersect(&[1, 2]).diff(&[1]),
        vec![2, 2]
    );
    assert_eq!(
        collect([1, 2, 3]).multiply(2).unique_by(|v| *v),
        vec![1, 2, 3]
    );
}

#[test]
fn keyed_replace_is_right_biased_union_is_left_biased() {
    let a = collect(["a", "b", "c"]).combine([1, 2, 3]).unwrap();
    assert_eq!(collect(["a"]).combine([1, 2]), Err(LengthMismatch));
    let b = KeyedCollection::new([("a", 4), ("b", 2), ("d", 5)]);
    assert_eq!(a.clone().union(b.clone()).values(), vec![1, 2, 3, 5]);
    assert_eq!(a.clone().replace(b.clone()).values(), vec![4, 2, 3, 5]);
    assert_eq!(a.clone().intersect_assoc(&b).keys(), vec!["b"]);
    assert_eq!(a.clone().diff_assoc(&b).keys(), vec!["a", "c"]);
    assert_eq!(a.clone().intersect_by_keys(&b).keys(), vec!["a", "b"]);
    assert_eq!(a.clone().diff_keys(&b).keys(), vec!["c"]);
    assert_eq!(a.flip().sort_keys_desc().first(), Some(&(3, "c")));
}

#[test]
fn lazy_sharing_does_not_repeat_work_or_read_past_deadline() {
    let produced = std::cell::Cell::new(0);
    let replay = collect_lazy((0..10).inspect(|_| produced.set(produced.get() + 1))).remember();
    assert_eq!(produced.get(), 0);
    let mut first = replay.iter();
    assert_eq!(first.next(), Some(0));
    assert_eq!(replay.iter().take(3).collect::<Vec<_>>(), [0, 1, 2]);
    assert_eq!(first.next(), Some(1));
    assert_eq!(produced.get(), 3);
    assert_eq!(replay.iter().count(), 10);
    assert_eq!(first.count(), 8);
    assert_eq!(produced.get(), 10);
    let none = collect_lazy((0..).inspect(|_| panic!("polled after timeout")))
        .take_until_timeout(Instant::now())
        .values();
    assert!(none.is_empty());
    assert_eq!(
        collect_lazy(0..2).chunk(usize::MAX).next().unwrap(),
        vec![0, 1]
    );
    assert_eq!(
        collect(0..10)
            .lazy()
            .skip_while(|n| *n < 3)
            .take_while(|n| *n < 5)
            .flat_map(|n| [n, n])
            .values(),
        vec![3, 3, 4, 4]
    );
}
