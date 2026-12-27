use rf::prelude::*;

#[test]
fn utc_and_local_dates_follow_the_instant() -> Result<(), jiff::Error> {
    let before = Date::parse("2026-03-29T01:59:59.123456789+01:00")?;
    let after = Date::parse("2026-03-29T01:00:00Z")?;
    Date::with_now(before, || {
        assert_eq!(Date::in_timezone("Europe/Zurich")?.hour(), 1);
        assert_eq!(Date::in_timezone("America/New_York")?.day(), 28);
        assert_eq!(today().day(), 29);
        assert_eq!(
            Date::with_now(after, || Date::in_timezone("Europe/Zurich"))?.hour(),
            3
        );
        assert_eq!(now(), before);
        assert!(Date::in_timezone("Not/A_Zone").is_err());
        Ok::<(), jiff::Error>(())
    })?;
    assert!(Date::parse("2026-03-29T01:00:00").is_err());
    assert!(Date::parse("2026-02-29T12:00:00Z").is_err());
    assert_eq!(
        serde_json::to_string(&before).unwrap(),
        "\"2026-03-29T00:59:59.123456789Z\""
    );
    Ok(())
}

#[auto_await]
fn scoped(instant: jiff::Timestamp) -> (jiff::Timestamp, jiff::Timestamp) {
    let implicit = Date::with_now_async(instant, async {
        tokio::task::yield_now().await;
        now()
    });
    let explicit = Date::with_now_async(instant, async { Date::now() }).await;
    (implicit, explicit)
}

#[tokio::test]
async fn clocks_do_not_leak_between_interleaved_futures() -> Result<(), jiff::Error> {
    let a = Date::parse("2026-10-25T02:30:00+02:00")?;
    let b = Date::parse("2026-10-25T02:30:00+01:00")?;
    let (left, right) = tokio::join!(scoped(a), scoped(b));
    assert_eq!(left, (a, a));
    assert_eq!(right, (b, b));
    assert_eq!(b.duration_since(a).as_secs(), 3600);

    Date::with_now_async(a, async {
        let work = Date::with_now_async(b, async {
            assert_eq!(now(), b);
            std::future::pending::<()>().await;
        });
        tokio::select! {
            biased;
            _ = work => unreachable!(),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(now(), a);
    })
    .await;
    Ok(())
}

#[test]
fn timezone_macro_uses_the_requested_zone() {
    let zoned = rf_macros::now!("Europe/Zurich").unwrap();
    assert_eq!(zoned.time_zone().iana_name(), Some("Europe/Zurich"));
    assert!(rf_macros::now!("Unknown/Zone").is_err());
    assert_eq!(rf_macros::now!("%Y-%m-%d").len(), 10);
}
