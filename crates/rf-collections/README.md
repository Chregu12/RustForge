# Collections

`rf::collect` wraps an iterator in `Collection<T>`. Use `KeyedCollection<K, V>`
to preserve insertion order and application keys. Use `rf_collections::collect_lazy`
to keep work deferred.

```rust
use rf_collections::{collect, collect_lazy};

let active = collect(1..=10).where_between(|x| *x, 3..=7).sort_desc();
assert_eq!(active.sole_where(|x| *x == 6), Ok(&6));
assert_eq!(active.split(2).iter().map(|group| group.count()).collect::<Vec<_>>(), [3, 2]);

let pages = collect_lazy(0..).filter(|n| n % 2 == 0).take(6).remember();
assert_eq!(pages.iter().take(3).collect::<Vec<_>>(), [0, 2, 4]);
assert_eq!(pages.iter().count(), 6);
```

`sole` and `sole_where` return distinct errors for zero and multiple matches.
`split(n)` balances items across up to `n` groups. For the earlier fixed-size
behavior, call `chunk(size)`. `remember()` retains values read so far. Bound an
unending source with `take` or `take_until_timeout` before replaying it. The
deadline is checked before polling the iterator. It cannot interrupt a blocking
iterator after polling has started.

## Structured data

```rust
use rf_collections::data::{data_get, data_fill, data_forget, dot, undot};
use serde_json::json;

let mut data = json!({"users":[{"name":"Ada"},{"name":"Emil","timezone":"UTC"}]});
data_fill(&mut data, "users.*.timezone", "Europe/Zurich")?;
assert_eq!(data_get(&data, "users.*.timezone"), Some(json!(["Europe/Zurich","UTC"])));
data_forget(&mut data, "users.0.name")?;
assert_eq!(undot(&dot(&data))?, data);
# Ok::<(),rf_collections::data::DataError>(())
```

Use `get` for a borrowed lookup and `data_get` for a projection. Paths support
wildcards, `{first}`, `{last}` and escaped field names. A failed write to a
multi-target path leaves the original value intact. The
[structured-data tests](tests/data_paths.rs) exercise both errors and
round trips. [Operation tests](tests/operations.rs) cover pairing, grouping,
ordered keys, lazy replay and collection pipelines.

```sh
cargo test --locked -p rf-collections
```
