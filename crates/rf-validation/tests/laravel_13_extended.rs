use rf_validation::{rules::*, Rule, Validator};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

async fn check(
    rule: impl Rule,
    valid: Value,
    invalid: Value,
    context: &HashMap<String, Value>,
) -> String {
    assert!(
        rule.validate(&valid, context).await.is_ok(),
        "{} positive",
        rule.name()
    );
    assert!(
        rule.validate(&invalid, context).await.is_err(),
        "{} negative",
        rule.name()
    );
    rule.name().to_owned()
}

fn index_case_names(probe: &str, actual: impl IntoIterator<Item = String>) {
    let index: Value = serde_json::from_str(include_str!("../laravel-13-rules.json")).unwrap();
    let expected: BTreeSet<_> = index["rules"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, rule)| rule["probe"] == probe)
        .map(|(name, _)| name.clone())
        .collect();
    assert_eq!(actual.into_iter().collect::<BTreeSet<_>>(), expected);
}

#[tokio::test]
async fn native_rule_probes_cover_the_remaining_scalar_and_composite_rules() {
    let context = HashMap::from([
        ("compare".into(), json!("5")),
        ("items".into(), json!([{"id": 10}, {"id": 11}])),
    ]);
    let mut names = Vec::new();
    async fn boxed(
        rule: Box<dyn Rule>,
        valid: Value,
        invalid: Value,
        context: &HashMap<String, Value>,
    ) -> String {
        assert!(
            rule.validate(&valid, context).await.is_ok(),
            "{} positive",
            rule.name()
        );
        assert!(
            rule.validate(&invalid, context).await.is_err(),
            "{} negative",
            rule.name()
        );
        rule.name().to_owned()
    }
    let measures = [
        (MeasureLimit::Size(2.into()), "éü", "abc"),
        (MeasureLimit::Min(2.into()), "éü", "a"),
        (MeasureLimit::Max(2.into()), "éü", "abc"),
        (
            MeasureLimit::Between {
                min: 2.into(),
                max: 3.into(),
            },
            "abc",
            "a",
        ),
    ];
    for (limit, yes, no) in measures {
        names.push(
            check(
                MeasureRule {
                    measure: Measure::Characters,
                    limit,
                },
                json!(yes),
                json!(no),
                &context,
            )
            .await,
        );
        assert!(MeasureRule {
            measure: Measure::Items,
            limit
        }
        .validate(&json!([1, 2]), &context)
        .await
        .is_ok());
    }
    for (order, yes, no) in [
        (MeasurementOrder::Greater, "5.01", "5.00"),
        (MeasurementOrder::GreaterOrEqual, "5.00", "4.99"),
        (MeasurementOrder::Less, "4.99", "5.00"),
        (MeasurementOrder::LessOrEqual, "5.00", "5.01"),
    ] {
        names.push(
            check(
                CompareMeasureRule {
                    measure: Measure::Number,
                    order,
                    field: "compare".into(),
                },
                json!(yes),
                json!(no),
                &context,
            )
            .await,
        );
    }
    assert_eq!(
        check(
            DecimalMultipleRule(Decimal::new(3, 1)),
            json!("0.9"),
            json!("1.0"),
            &context
        )
        .await,
        "multiple_of"
    );
    let date = chrono::DateTime::parse_from_rfc3339("2026-12-27T03:00:00Z")
        .unwrap()
        .to_utc();
    for (order, yes, no) in [
        (DateOrder::After, "2026-12-29", "2026-12-28"),
        (DateOrder::AfterOrEqual, "2026-12-28", "2026-12-27"),
        (DateOrder::Before, "2026-12-27", "2026-12-28"),
        (DateOrder::BeforeOrEqual, "2026-12-28", "2026-12-29"),
        (DateOrder::Equal, "2026-12-28T01:00:00+01:00", "2026-12-29"),
    ] {
        names.push(
            check(
                DateComparisonRule {
                    order,
                    boundary: DateBoundary::RelativeDays { days: 1, now: date },
                },
                json!(yes),
                json!(no),
                &context,
            )
            .await,
        );
    }
    let field_dates = HashMap::from([(
        "range".into(),
        json!([{"start": "2026-12-25", "finish": "2026-12-26"}]),
    )]);
    assert!(DateComparisonRule {
        order: DateOrder::After,
        boundary: DateBoundary::Field("range.*.start".into())
    }
    .validate_field("range.0.finish", Some(&json!("2026-12-26")), &field_dates)
    .await
    .is_ok());

    #[derive(serde::Deserialize, PartialEq)]
    #[serde(rename_all = "snake_case")]
    enum Role {
        Editor,
        Reader,
        Admin,
    }
    names.push(
        check(
            EnumRule::new()
                .only([Role::Editor, Role::Reader])
                .except([Role::Reader]),
            json!("editor"),
            json!("reader"),
            &context,
        )
        .await,
    );
    names.push(
        check(
            AnyOfRule::new(vec![
                vec![Box::new(StringRule), Box::new(StartsWithRule::new("id-"))],
                vec![Box::new(IntegerRule), Box::new(MinRule::new(42))],
            ]),
            json!(42),
            json!("not-an-id"),
            &context,
        )
        .await,
    );
    names.push(
        check(
            ArrayMembershipRule::InArray("items.*.id".into()),
            json!(11),
            json!("11"),
            &context,
        )
        .await,
    );
    names.push(
        check(
            ArrayMembershipRule::InArrayKeys(vec!["id".into()]),
            json!({"id": null}),
            json!({"name": "x"}),
            &context,
        )
        .await,
    );
    assert_eq!(
        check(
            ScalarRule::AllowedArrayKeys(vec!["id".into()]),
            json!({"id": 1}),
            json!({"id": 1, "admin": true}),
            &context
        )
        .await,
        "array"
    );
    names.push("array_keys".into());
    names.push(
        check(
            TimezoneRule::default().regions(["Europe"]),
            json!("Europe/Zurich"),
            json!("Example/Nowhere"),
            &context,
        )
        .await,
    );
    let ascii = TextEncodingRule::new("ascii").unwrap();
    names.push(check(ascii, json!("name"), json!("café"), &context).await);
    assert!(TextEncodingRule::new("UTF-8")
        .unwrap()
        .check_bytes(&[0xff])
        .is_err());
    assert!(TextEncodingRule::new("UTF-16LE")
        .unwrap()
        .check_bytes(&[0x00, 0xd8])
        .is_err());
    assert!(TextEncodingRule::new("windows-1252")
        .unwrap()
        .check_bytes(b"\xe9")
        .is_ok());

    let rules: Vec<(Box<dyn Rule>, Value, Value)> = vec![
        (Box::new(AlphaRule), json!("Rust"), json!("Rust1")),
        (Box::new(AlphaNumericRule), json!("Rust1"), json!("Rust!")),
        (Box::new(DateRule), json!("2024-02-29"), json!("2025-02-29")),
        (
            Box::new(DateFormatRule::new("%d/%m/%Y")),
            json!("29/02/2024"),
            json!("2024-02-29"),
        ),
        (
            Box::new(DifferentRule::new("compare")),
            json!("6"),
            json!("5"),
        ),
        (Box::new(DigitsRule::new(3)), json!("001"), json!("+00")),
        (
            Box::new(DigitsBetweenRule::new(2, 3)),
            json!("001"),
            json!("0001"),
        ),
        (Box::new(DistinctRule), json!([1, 2]), json!([1, 1])),
        (
            Box::new(EmailRule),
            json!("user@example.test"),
            json!("no-at-sign"),
        ),
        (
            Box::new(EndsWithRule::new(".txt")),
            json!("file.txt"),
            json!("file.pdf"),
        ),
        (
            Box::new(InRule::new(vec!["live", "demo"])),
            json!("demo"),
            json!("invalid"),
        ),
        (Box::new(IntegerRule), json!(2), json!(2.2)),
        (Box::new(IpRule), json!("::1"), json!("256.1.2.3")),
        (Box::new(LowercaseRule), json!("small"), json!("Small")),
        (
            Box::new(NotInRule::new(vec!["internal"])),
            json!("public"),
            json!("internal"),
        ),
        (Box::new(NumericRule), json!("1.2"), json!("1.2x")),
        (
            Box::new(RegexRule::new(r"^foo[0-9]+$").unwrap()),
            json!("foo9"),
            json!("foo"),
        ),
        (Box::new(RequiredRule), json!(false), json!(" ")),
        (
            Box::new(RequiredIfRule::new_string("compare", "5")),
            json!("set"),
            Value::Null,
        ),
        (
            Box::new(RequiredUnlessRule::new_string("compare", "6")),
            json!("set"),
            Value::Null,
        ),
        (
            Box::new(RequiredWithRule::new("compare")),
            json!("set"),
            Value::Null,
        ),
        (
            Box::new(RequiredWithoutRule::new("unknown")),
            json!("set"),
            Value::Null,
        ),
        (Box::new(SameRule::new("compare")), json!("5"), json!("6")),
        (
            Box::new(StartsWithRule::new("prod")),
            json!("prod-1"),
            json!("dev-1"),
        ),
        (Box::new(StringRule), json!("hello"), json!(42)),
        (Box::new(UppercaseRule), json!("CAPS"), json!("Caps")),
        (
            Box::new(UrlRule),
            json!("https://example.test/path"),
            json!("no-url"),
        ),
        (
            Box::new(UuidRule),
            json!("01890d5e-a2b5-74d3-aeef-4e844427031e"),
            json!("wrong-uuid"),
        ),
    ];
    for (rule, yes, no) in rules {
        let name = boxed(rule, yes, no, &context).await;
        names.push(if name == "alpha_numeric" {
            "alpha_num".to_owned()
        } else {
            name
        });
    }
    index_case_names("native", names);
}

#[tokio::test]
async fn exclusion_rules_remove_nested_values_before_validation_and_output() {
    let mut names = Vec::new();
    for (rule, exclude, retain) in [
        (ExcludeRule::Always, json!({}), None),
        (
            ExcludeRule::If {
                field: "mode".into(),
                values: vec![json!("draft")],
            },
            json!({"mode": "draft"}),
            Some(json!({"mode": "live"})),
        ),
        (
            ExcludeRule::Unless {
                field: "mode".into(),
                values: vec![json!("live")],
            },
            json!({"mode": "draft"}),
            Some(json!({"mode": "live"})),
        ),
        (
            ExcludeRule::With("mode".into()),
            json!({"mode": null}),
            Some(json!({})),
        ),
        (
            ExcludeRule::Without("mode".into()),
            json!({}),
            Some(json!({"mode": null})),
        ),
    ] {
        let validation_rules = || {
            HashMap::from([
                (
                    "row.admin",
                    vec![
                        Box::new(RequiredRule) as Box<dyn Rule>,
                        Box::new(rule.clone()),
                    ],
                ),
                (
                    "record",
                    vec![Box::new(FieldRule::Prohibits(vec!["row.admin".into()])) as Box<dyn Rule>],
                ),
            ])
        };
        let make_data = |mut data: Value| {
            data["row"] = json!({"admin": true, "name": "keep"});
            data["record"] = json!(true);
            serde_json::from_value(data).unwrap()
        };
        let cleaned = Validator::quick_validate_nested(make_data(exclude), validation_rules())
            .await
            .unwrap();
        assert!(cleaned.all()["row"].get("admin").is_none());
        assert_eq!(cleaned.all()["row"]["name"], "keep");
        if let Some(retain) = retain {
            let errors = Validator::quick_validate_nested(make_data(retain), validation_rules())
                .await
                .unwrap_err();
            assert!(errors.get("record").is_some());
        }
        names.push(rule.name().to_owned());
    }
    index_case_names("exclude", names);
}

#[tokio::test]
async fn checks_a_real_isolated_database_and_authenticated_password_provider() {
    use sea_orm::{ConnectionTrait, Database};
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared("CREATE TABLE members (id INTEGER PRIMARY KEY, email TEXT NOT NULL)")
        .await
        .unwrap();
    db.execute_unprepared("INSERT INTO members VALUES (1, 'member@example.test')")
        .await
        .unwrap();
    let context = HashMap::new();
    let exists = check(
        SimpleExistsRule::new(db.clone(), "members", "id"),
        json!(1),
        json!(2),
        &context,
    )
    .await;
    let unique = check(
        SimpleUniqueRule::new(db.clone(), "members", "email"),
        json!("new'o@example.test"),
        json!("member@example.test"),
        &context,
    )
    .await;
    assert!(SimpleUniqueRule::new(db, "members", "email")
        .except(1)
        .validate(&json!("member@example.test"), &context)
        .await
        .is_ok());

    struct TestCredential {
        hasher: rf_auth::PasswordHasher,
        hash: String,
    }
    #[async_trait::async_trait]
    impl CurrentCredential for TestCredential {
        async fn verify(&self, candidate: &str) -> Result<bool, String> {
            self.hasher
                .verify(candidate, &self.hash)
                .map_err(|error| error.to_string())
        }
    }
    let hasher = rf_auth::PasswordHasher::bcrypt(4).unwrap();
    let hash = hasher.hash("correct fixture phrase").unwrap();
    let password = CurrentPasswordRule::new(Arc::new(TestCredential { hasher, hash }));
    assert!(!password.runs_in_precognition());
    let password = check(
        password,
        json!("correct fixture phrase"),
        json!("incorrect fixture phrase"),
        &context,
    )
    .await;
    index_case_names("services", [exists, unique, password]);
}

#[cfg(feature = "dns")]
#[tokio::test]
async fn active_url_and_email_query_a_local_dns_resolver_only() {
    use hickory_proto::{
        op::{Message, ResponseCode},
        rr::{
            rdata::{A, AAAA, MX},
            Name, RData, Record, RecordType,
        },
    };
    use std::{
        net::{Ipv4Addr, Ipv6Addr},
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::net::UdpSocket;

    let socket = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = socket.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let received = requests.clone();
    let server = tokio::spawn(async move {
        let mut packet = [0; 2048];
        while let Ok((length, peer)) = socket.recv_from(&mut packet).await {
            let request = Message::from_vec(&packet[..length]).unwrap();
            let query = request.queries[0].clone();
            let name = query.name().to_ascii();
            let mut response = Message::response(request.metadata.id, request.metadata.op_code);
            response.metadata.recursion_desired = true;
            response.metadata.recursion_available = true;
            response.add_query(query.clone());
            let answer = match (name.as_str(), query.query_type()) {
                ("active.fixture.test.", RecordType::A) => Some(RData::A(A(Ipv4Addr::LOCALHOST))),
                ("active6.fixture.test.", RecordType::AAAA) => {
                    Some(RData::AAAA(AAAA(Ipv6Addr::LOCALHOST)))
                }
                ("mail.fixture.test.", RecordType::MX) => Some(RData::MX(MX::new(
                    10,
                    Name::from_ascii("mx.fixture.test.").unwrap(),
                ))),
                ("disabled.fixture.test.", RecordType::MX) => {
                    Some(RData::MX(MX::new(0, Name::root())))
                }
                (
                    "disabled.fixture.test."
                    | "mail.fixture.test."
                    | "active.fixture.test."
                    | "active6.fixture.test.",
                    _,
                ) => None,
                _ => {
                    response.metadata.response_code = ResponseCode::NXDomain;
                    None
                }
            };
            if let Some(record) = answer {
                response.add_answer(Record::from_rdata(query.name().clone(), 0, record));
            }
            socket
                .send_to(&response.to_vec().unwrap(), peer)
                .await
                .unwrap();
            received.fetch_add(1, Ordering::SeqCst);
        }
    });

    assert!(LoopbackValidationDns::new("192.0.2.1:53".parse().unwrap()).is_err());
    let resolver = Arc::new(LoopbackValidationDns::new(endpoint).unwrap());
    let active = ActiveUrlRule::new(resolver.clone());
    let data = HashMap::new();
    assert!(active
        .validate(&json!("https://active6.fixture.test"), &data)
        .await
        .is_ok());
    let active_name = check(
        active,
        json!("https://active.fixture.test/path"),
        json!("https://missing.fixture.test"),
        &data,
    )
    .await;
    let email = DnsEmailRule::new(resolver.clone());
    assert_eq!(
        check(
            email,
            json!("person@mail.fixture.test"),
            json!("person@disabled.fixture.test"),
            &data
        )
        .await,
        "email"
    );
    let fallback = DnsEmailRule::new(resolver.clone());
    assert!(fallback
        .validate(&json!("person@active.fixture.test"), &data)
        .await
        .is_ok());
    assert!(DnsEmailRule::new(resolver)
        .require_mx()
        .validate(&json!("person@active.fixture.test"), &data)
        .await
        .is_err());
    assert!(requests.load(Ordering::SeqCst) >= 5);
    server.abort();
    index_case_names("dns", [active_name]);
}

#[test]
fn typed_upload_rules_use_content_and_keep_extension_checks_distinct() {
    let bytes = include_bytes!("fixtures/validation-upload.png");
    let photo = Upload {
        filename: "sample.png",
        bytes,
    };
    let disguised = Upload {
        filename: "sample.png",
        bytes: b"this is text, not an image",
    };
    let misleading_name = Upload {
        filename: "sample.txt",
        bytes,
    };
    let mut names = Vec::new();
    for (rule, good, bad) in [
        (
            UploadRule::File,
            photo,
            Upload {
                filename: "../sample.png",
                bytes,
            },
        ),
        (
            UploadRule::Extensions(vec!["png".into()]),
            photo,
            misleading_name,
        ),
        (UploadRule::Image { allow_svg: false }, photo, disguised),
        (
            UploadRule::MimeTypes(vec!["image/*".into()]),
            photo,
            disguised,
        ),
        (
            UploadRule::Mimes(vec!["png".into()]),
            misleading_name,
            disguised,
        ),
    ] {
        assert!(rule.check(Some(good)).is_ok(), "{} positive", rule.name());
        assert!(rule.check(Some(bad)).is_err(), "{} negative", rule.name());
        names.push(rule.name().to_owned());
    }
    assert!(UploadRule::Required.check(None).is_err());
    assert!(UploadRule::Size(UploadSize::Exact(bytes.len() as u64))
        .check(Some(photo))
        .is_ok());
    assert!(UploadRule::Size(UploadSize::Max(0))
        .check(Some(photo))
        .is_err());
    assert!(
        UploadRule::Encoding(TextEncodingRule::new("UTF-8").unwrap())
            .check(Some(disguised))
            .is_ok()
    );
    let excessive = vec![b'x'; MAX_CONTENT_INSPECTION_BYTES + 1];
    assert!(UploadRule::MimeTypes(vec!["text/plain".into()])
        .check(Some(Upload {
            filename: "large.txt",
            bytes: &excessive
        }))
        .is_err());
    index_case_names("upload", names);
}

#[cfg(feature = "image-content")]
#[test]
fn dimensions_read_real_image_metadata_and_apply_ratio_bounds() {
    let bytes = include_bytes!("fixtures/validation-upload.png");
    let photo = Upload {
        filename: "sample.png",
        bytes,
    };
    let exact = UploadRule::Dimensions(ImageDimensionsRule {
        width: Some(3),
        height: Some(2),
        ratio: Some((3, 2)),
        min_ratio: Some((4, 3)),
        max_ratio: Some((8, 5)),
        ..Default::default()
    });
    let bad_ratio = UploadRule::Dimensions(ImageDimensionsRule {
        max_ratio: Some((1, 1)),
        ..Default::default()
    });
    assert!(exact.check(Some(photo)).is_ok());
    assert!(bad_ratio.check(Some(photo)).is_err());
    assert!(exact
        .check(Some(Upload {
            filename: "sample.png",
            bytes: &bytes[..10]
        }))
        .is_err());
    let avif = include_bytes!("fixtures/validation-upload.avif");
    let avif_dimensions = UploadRule::Dimensions(ImageDimensionsRule {
        width: Some(96),
        height: Some(64),
        ratio: Some((3, 2)),
        ..Default::default()
    });
    assert!(avif_dimensions
        .check(Some(Upload {
            filename: "fixture.avif",
            bytes: avif
        }))
        .is_ok());
    assert!(avif_dimensions
        .check(Some(Upload {
            filename: "fixture.avif",
            bytes: &avif[..20]
        }))
        .is_err());
    let heif = include_bytes!("fixtures/validation-upload.heic");
    assert!(avif_dimensions
        .check(Some(Upload {
            filename: "fixture.heic",
            bytes: heif
        }))
        .is_ok());
    index_case_names("image", [exact.name().to_owned()]);
}

#[tokio::test]
async fn wildcard_distinct_supports_strict_and_case_insensitive_peers() {
    let values = || {
        serde_json::from_value(json!({"rows": [
            {"code": "Alpha"}, {"code": "alpha"}, {"code": 2}, {"code": "2"},
        ]}))
        .unwrap()
    };
    let rules = |mode| {
        HashMap::from([(
            "rows.*.code",
            vec![Box::new(DistinctFieldRule::new("rows.*.code").comparison(mode)) as Box<dyn Rule>],
        )])
    };
    assert!(
        Validator::quick_validate_nested(values(), rules(DistinctComparison::Strict))
            .await
            .is_ok()
    );
    let errors = Validator::quick_validate_nested(values(), rules(DistinctComparison::IgnoreCase))
        .await
        .unwrap_err();
    assert!(errors.get("rows.0.code").is_some() && errors.get("rows.1.code").is_some());
    assert!(errors.get("rows.2.code").is_none());
    let errors =
        Validator::quick_validate_nested(values(), rules(DistinctComparison::NumericEquivalent))
            .await
            .unwrap_err();
    assert!(errors.get("rows.2.code").is_some() && errors.get("rows.3.code").is_some());
}
