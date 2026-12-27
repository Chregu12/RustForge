#![cfg(feature = "localization")]

use axum::{extract::Extension, http::HeaderMap, routing::get, Router};
use rf::{
    prelude::{AcceptLanguage, I18n, TranslationCatalog},
    Application,
};
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Barrier};

#[tokio::test]
async fn concurrent_languages_do_not_modify_the_application_catalog() {
    async fn show(
        language: AcceptLanguage,
        Extension(catalog): Extension<Arc<I18n>>,
        Extension(barrier): Extension<Arc<Barrier>>,
    ) -> (HeaderMap, String) {
        let local = catalog.for_locale(&language.0);
        barrier.wait().await;
        let greeting = local.trans("welcome", None);
        assert_eq!(rf::app_locale(None), language.0);
        assert_eq!(rf::__("welcome"), greeting);
        assert_eq!(rf::trans_locale("welcome", "fr"), "Bienvenue");
        let mut headers = HeaderMap::new();
        headers.insert("vary", "Origin".parse().unwrap());
        (headers, greeting)
    }

    let catalog = Arc::new(
        I18n::new("en")
            .add_catalog(TranslationCatalog::new("en").add("welcome", "Hello".into()))
            .add_catalog(TranslationCatalog::new("de").add("welcome", "Grüezi".into()))
            .add_catalog(TranslationCatalog::new("fr").add("welcome", "Bienvenue".into())),
    );
    let app = Application::from_router(
        Router::new()
            .route("/", get(show))
            .layer(Extension(Arc::new(Barrier::new(3)))),
    )
    .with_localization(catalog.clone());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server =
        tokio::spawn(async move { axum::serve(listener, app.into_router()).await.unwrap() });
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let visit = |path: &str, preference: &str, locale: &'static str, text: &'static str| {
        let request = client
            .get(format!("http://{address}/{path}"))
            .header("accept-language", preference);
        async move {
            let response = request.send().await.unwrap().error_for_status().unwrap();
            assert_eq!(response.headers()["content-language"], locale);
            assert!(response
                .headers()
                .get_all("vary")
                .iter()
                .any(|value| value == "Origin"));
            assert!(response.headers().get_all("vary").iter().any(|value| value
                .to_str()
                .unwrap()
                .split(',')
                .any(|entry| entry.trim().eq_ignore_ascii_case("accept-language"))));
            assert_eq!(response.text().await.unwrap(), text);
        }
    };
    tokio::join!(
        visit("", "fr;q=0.5, de-CH;q=0.9", "de", "Grüezi"),
        visit("?locale=fr", "de", "fr", "Bienvenue"),
        visit("", "xx", "en", "Hello")
    );
    assert_eq!(catalog.locale(), "en");
    assert_eq!(catalog.trans("welcome", None), "Hello");
    server.abort();
}

#[tokio::test]
async fn nested_jobs_restore_the_outer_language_after_switch_or_cancellation() {
    let en = TranslationCatalog::new("en")
        .add("welcome", "Hello :name".into())
        .add("seats", "{1} One seat|[2,*] :count seats".into());
    let de = TranslationCatalog::new("de")
        .add("welcome", "Grüezi :name".into())
        .add("seats", "{1} Ein Platz|[2,*] :count Plätze".into());
    let catalog = I18n::new("en").add_catalog(en).add_catalog(de);
    let original = rf::app_locale(None);
    let names = std::collections::HashMap::from([("name".into(), "Kim".into())]);
    rf::with_locale(catalog.clone(), async {
        assert_eq!(rf::trans("welcome", &names), "Hello Kim");
        assert_eq!(rf::trans_choice("seats", 1, &names), "One seat");
        rf::with_locale(catalog.clone(), async {
            assert_eq!(rf::app_locale(Some("de")), "de");
            tokio::task::yield_now().await;
            assert_eq!(rf::trans("welcome", &names), "Grüezi Kim");
            assert_eq!(rf::trans_choice("seats", 3, &names), "3 Plätze");
        })
        .await;
        let pending = rf::with_locale(catalog.for_locale("de"), std::future::pending::<()>());
        assert!(tokio::time::timeout(Duration::from_millis(10), pending)
            .await
            .is_err());
        assert_eq!(rf::app_locale(None), "en");
        assert_eq!(rf::trans_choice("seats", 3, &names), "3 seats");
    })
    .await;
    assert_eq!(rf::app_locale(None), original);
}
