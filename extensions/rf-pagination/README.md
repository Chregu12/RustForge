# rf-pagination

Build numbered page metadata, link sets and accessible HTML navigation for
offset and cursor pagination. The renderer includes Tailwind and Bootstrap 3, 4 and 5
styles and supports custom labels and a named page or cursor parameter.

```rust
use rf_pagination::{PaginationTheme, PaginationUrl, PaginationView, Paginator};

let page = Paginator::new(132, 15, 2)?;
let url = PaginationUrl::new("/products?category=books&orders=4", "products")?;
let html = PaginationView {
    theme: PaginationTheme::Bootstrap5,
    ..PaginationView::default()
}.numbered(&page, &url);
# Ok::<(), rf_pagination::PaginationError>(())
```

The URL retains filters, the fragment and other paginators' parameters.
`PaginationView::simple` renders directional links, and `cursor` uses the
opaque tokens in a `CursorPaginatedResponse`. Escape user-provided labels and
URLs by passing them directly to the renderer.

```bash
cargo test --locked -p rf-pagination --test rendered_navigation
```
