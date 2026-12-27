use rf_package_dev::{
    AssetType, Discovery, DiscoveryConfig, Package, PublishAction, PublishConfig, PublishPlan,
};
use std::{fs, path::Path};
use tempfile::tempdir;
fn fixture(dir: &Path, name: &str) -> Package {
    for d in [
        "config",
        "views/cards",
        "public/css",
        "lang",
        "migrations/20260101000000_catalog",
    ] {
        fs::create_dir_all(dir.join(d)).unwrap();
    }
    for (file, body) in [
        ("config/shop.toml", "enabled = true\n[api]\nlevel = 5\n"),
        ("views/cards/shop.html", "base template"),
        ("public/css/shop.css", "p { color: navy; }"),
        ("lang/de.json", r#"{"title":"Katalog","add":"Erstellen"}"#),
        (
            "migrations/20260101000000_catalog/up.sql",
            "CREATE TABLE catalog (id INTEGER);",
        ),
        (
            "migrations/20260101000000_catalog/down.sql",
            "DROP TABLE catalog;",
        ),
    ] {
        fs::write(dir.join(file), body).unwrap();
    }
    let file = dir.join("rf-package.toml");
    fs::write(
        &file,
        format!(
            r#"
name="{name}"
configs=["config/shop.toml"]
migrations=["migrations/20260101000000_catalog"]
views=["views"]
[tags]
web=["views","public","translations"]
data=["config","migrations"]
"#
        ),
    )
    .unwrap();
    Package::from_manifest(file).unwrap()
}
#[tokio::test]
async fn relocated_groups_and_application_overrides() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let catalog = fixture(&root.join("billing module"), "catalog");
    let app = tempdir().unwrap();
    let dest = app.path();
    let found = Discovery::with_config(DiscoveryConfig {
        search_paths: vec![root.to_owned()],
        ..Default::default()
    })
    .discover_all()
    .await
    .unwrap();
    assert_eq!(found.len(), 1);
    let before = catalog.view_file(dest, "cards/shop.html").unwrap();
    assert_eq!(fs::read_to_string(&before).unwrap(), "base template");
    catalog.publish_tag("web", dest).await.unwrap();
    assert!(dest.join("public/vendor/catalog/css/shop.css").is_file());
    assert!(!dest.join("config/shop.toml").exists());
    let local = catalog.view_file(dest, "cards/shop.html").unwrap();
    assert_ne!(before, local);
    fs::write(&local, "my template").unwrap();
    fs::write(
        dest.join("lang/vendor/catalog/de.json"),
        r#"{"title":"Angebot"}"#,
    )
    .unwrap();
    catalog.publish_tag("web", dest).await.unwrap();
    assert_eq!(
        catalog.translations(dest, "de").unwrap(),
        serde_json::json!({"title":"Angebot","add":"Erstellen"})
    );
    assert_eq!(
        fs::read_to_string(catalog.view_file(dest, "cards/shop.html").unwrap()).unwrap(),
        "my template"
    );
    catalog.publish_tag("data", dest).await.unwrap();
    assert!(dest
        .join("src/migrations/20260101000000_catalog/up.sql")
        .is_file());
    fs::write(dest.join("config/shop.toml"), "[api]\nlimit = 2").unwrap();
    assert_eq!(
        catalog.config_values(dest, "shop.toml").unwrap(),
        serde_json::json!({"enabled":true,"api":{"limit":2}})
    );
    assert!(catalog.view_file(dest, "../shop.html").is_err());
}
#[test]
fn plans_are_preflighted_existing_only_and_backed_up() {
    let src = tempdir().unwrap();
    let catalog = fixture(src.path(), "catalog");
    let app = tempdir().unwrap();
    let config = app.path().join("config/shop.toml");
    fs::create_dir(config.parent().unwrap()).unwrap();
    fs::write(&config, "custom").unwrap();
    let options = PublishConfig {
        overwrite: true,
        ..Default::default()
    };
    let mut selective = PublishPlan::new(app.path(), options)
        .unwrap()
        .existing_only(true);
    for kind in catalog.groups() {
        selective.add(&catalog, kind).unwrap();
    }
    assert_eq!(selective.entries().filter(|i| i.changes()).count(), 1);
    assert!(selective
        .entries()
        .any(|e| e.action == PublishAction::Update));
    let backup = config.with_extension("toml.bak");
    fs::write(&backup, "older").unwrap();
    assert!(selective.apply().is_err());
    assert_eq!(fs::read_to_string(&config).unwrap(), "custom");
    fs::remove_file(&backup).unwrap();
    selective.apply().unwrap();
    assert_eq!(fs::read_to_string(&backup).unwrap(), "custom");
    assert!(fs::read_to_string(&config).unwrap().contains("enabled"));
    assert!(!app.path().join("public").exists());
    let other = tempdir().unwrap();
    let other = fixture(other.path(), "billing");
    let mut combined = PublishPlan::new(app.path(), Default::default()).unwrap();
    combined.add(&catalog, AssetType::Config).unwrap();
    assert!(combined.add(&other, AssetType::Config).is_err());
}
#[test]
fn missing_files_portability_and_malformed_manifests_are_errors() {
    let src = tempdir().unwrap();
    let file = src.path().join("rf-package.toml");
    for item in [
        "../other",
        r"C:\test.txt",
        "con.txt",
        "/absolute",
        "NUL",
        "a.txt:metadata",
        ".env",
        "name.",
    ] {
        fs::write(&file, format!("name='catalog'\nviews=['{item}']\n")).unwrap();
        assert!(Package::from_manifest(&file).is_err(), "{item}");
    }
    let package = fixture(src.path(), "catalog");
    let app = tempdir().unwrap();
    let mut plan = PublishPlan::new(app.path(), Default::default()).unwrap();
    plan.add(&package, AssetType::Config).unwrap();
    plan.add(&package, AssetType::Views).unwrap();
    fs::remove_file(src.path().join("views/cards/shop.html")).unwrap();
    assert!(plan.apply().is_err());
    assert_eq!(app.path().read_dir().unwrap().count(), 0);
}
#[cfg(unix)]
#[test]
fn linked_sources_and_destinations_never_publish() {
    use std::os::unix::fs::symlink;
    let src = tempdir().unwrap();
    let app = tempdir().unwrap();
    let other = tempdir().unwrap();
    let catalog = fixture(src.path(), "catalog");
    symlink(other.path(), app.path().join("config")).unwrap();
    symlink(other.path(), src.path().join("public/nested")).unwrap();
    let mut plan = PublishPlan::new(
        app.path(),
        PublishConfig {
            overwrite: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(plan.add(&catalog, AssetType::Config).is_err());
    assert!(plan.add(&catalog, AssetType::Public).is_err());
    assert_eq!(other.path().read_dir().unwrap().count(), 0);
}
