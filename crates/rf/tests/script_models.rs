#![cfg(feature = "sqlite")]
#![deny(unused_must_use)]

use rf::script::*;
use serde_json::json;

Model!(ScriptPost {
    title: String,
    timestamps = false,
    guarded,
    hasMany comments: ScriptComment (foreign_key = "post_id"),
    scope newest: order_by("id", "DESC") limit(1),
});

Model!(ScriptComment {
    body: String,
    post_id: i64,
    timestamps = false,
    belongsTo post: ScriptPost (foreign_key = "post_id"),
});

Model!(ScriptNote: text);

Model!(ScriptDraft {
    title: String,
    timestamps = false,
    softDeletes,
});

#[test]
fn soft_delete_helpers_and_scopes_return_script_types() {
    let mut draft = ScriptDraft::default();
    draft.soft_delete();
    assert!(draft.trashed());
    draft.restore();
    assert!(!draft.trashed());
    let _: QueryBuilder = ScriptDraft::only_trashed();
    let _: QueryBuilder = ScriptDraft::with_trashed();
}

#[test]
fn model_crud_and_query_chains_complete_synchronously() {
    DB::connection(":memory:");
    DB::statement("CREATE TABLE script_posts (id INTEGER PRIMARY KEY, title TEXT NOT NULL)");
    DB::statement(
        "CREATE TABLE script_comments (id INTEGER PRIMARY KEY, body TEXT, post_id INTEGER)",
    );
    DB::statement("CREATE TABLE script_notes (id INTEGER PRIMARY KEY, text TEXT)");

    let post = ScriptPost::create(json!({"title": "Draft"}));
    let id = post["id"].as_i64().unwrap();
    assert_eq!(ScriptPost::findOrFail(id)["title"], "Draft");
    assert!(ScriptPost::find(id + 1).is_none());
    assert_eq!(ScriptPost::updateById(id, json!({"title": "Published"})), 1);
    assert_eq!(ScriptPost::find_typed(id).unwrap().title, "Published");
    assert_eq!(ScriptPost::all_typed().len(), 1);
    assert_eq!(ScriptPost::paginate(10, 1).total, 1);
    assert!(ScriptPost::query().where_eq("id", id).exists());
    assert_eq!(ScriptPost::filter("title", "Published").get().len(), 1);
    assert_eq!(ScriptPost::newest().first().unwrap()["id"], id);
    assert_eq!(
        ScriptPost::firstOrCreate(json!({"id": id}), json!({}))["id"],
        id
    );

    ScriptComment::create(json!({"body": "A comment", "post_id": id}));
    let posts = ScriptPost::with(&["comments"]).where_eq("id", id).get();
    assert_eq!(posts[0].comments[0].body, "A comment");
    let mut posts = ScriptPost::all_typed();
    ScriptPost::load_comments_for(&mut posts);
    assert_eq!(posts[0].comments.len(), 1);
    ScriptPost::with_relations(&mut posts, &["comments.post"]);
    assert_eq!(
        posts[0].comments[0].post.as_ref().unwrap().title,
        "Published"
    );
    assert_eq!(
        ScriptPost::fill_guarded(json!({"title": "Allowed"}))["title"],
        "Allowed"
    );

    assert!(std::panic::catch_unwind(|| ScriptPost::create(json!({"id": 99}))).is_err());
    DB::begin_transaction();
    assert_eq!(ScriptPost::destroy(id), 1);
    assert_eq!(ScriptPost::count(), 0);
    DB::rollback();
    assert_eq!(ScriptPost::count(), 1);

    ScriptNote::create(json!({"text": "Simple model"}));
    assert_eq!(ScriptNote::all_typed()[0].text, "Simple model");
}
