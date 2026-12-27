use rf_authorization::{
    gates::Gate,
    policies::{Policy, PolicyAbility, PolicyRegistry},
    AuthorizationError, Decision,
};
use std::sync::{Arc, Mutex};

#[test]
fn gate_hooks_preserve_explicit_results_and_fail_closed() {
    let mut gate = Gate::<()>::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    gate.define("allow", Arc::new(|_, _| true));
    gate.define("deny", Arc::new(|_, _| false));
    gate.define_decision("defer", |_, _| None);
    gate.define_decision("blocked", |_, _| {
        panic!("before must short-circuit the rule")
    });
    gate.before(|_, ability| match ability {
        "blocked" => Some(Decision::DenyAsNotFound),
        "unregistered" => Some(Decision::Allow),
        _ => None,
    });
    let observed = Arc::clone(&calls);
    gate.after(move |_, ability, result| {
        observed.lock().unwrap().push((ability.to_owned(), result));
        Some(Decision::Allow)
    });
    gate.after(|_, _, _| Some(Decision::Deny));

    assert_eq!(gate.inspect(&(), "allow"), Decision::Allow);
    assert_eq!(gate.inspect(&(), "deny"), Decision::Deny);
    assert_eq!(gate.inspect(&(), "defer"), Decision::Allow);
    assert!(matches!(
        gate.authorize(&(), "blocked"),
        Err(AuthorizationError::NotFound)
    ));
    assert_eq!(gate.inspect(&(), "unregistered"), Decision::Deny);
    assert_eq!(
        *calls.lock().unwrap(),
        [
            ("allow".to_owned(), Some(Decision::Allow)),
            ("deny".to_owned(), Some(Decision::Deny)),
            ("defer".to_owned(), None),
            ("blocked".to_owned(), Some(Decision::DenyAsNotFound)),
        ]
    );
}

struct Document;
struct Member;
struct Auditor;

struct MemberPolicy;

impl Policy<Document> for MemberPolicy {
    type User = Member;

    fn before(&self, _: &Member, ability: PolicyAbility, _: Option<&Document>) -> Option<Decision> {
        (ability == PolicyAbility::Delete).then_some(Decision::DenyAsNotFound)
    }

    fn decide(&self, _: &Member, ability: PolicyAbility, _: Option<&Document>) -> Option<Decision> {
        match ability {
            PolicyAbility::View => None,
            PolicyAbility::Update => Some(Decision::Deny),
            _ => panic!("this fixture expects before to short-circuit"),
        }
    }

    fn after(
        &self,
        _: &Member,
        _: PolicyAbility,
        _: Option<&Document>,
        _: Option<Decision>,
    ) -> Option<Decision> {
        Some(Decision::Allow)
    }
}

struct AuditorPolicy;

impl Policy<Document> for AuditorPolicy {
    type User = Auditor;
}

#[test]
fn policy_resolution_is_typed_and_missing_configuration_denies() {
    let mut registry = PolicyRegistry::new();
    registry.register(MemberPolicy);
    registry.register(AuditorPolicy);
    let model = Document;

    assert!(registry.has_for::<Document, Member>());
    assert!(registry.has_for::<Document, Auditor>());
    assert_eq!(
        registry.inspect(&Member, "view", Some(&model)).unwrap(),
        Decision::Allow
    );
    assert_eq!(
        registry.inspect(&Member, "update", Some(&model)).unwrap(),
        Decision::Deny
    );
    assert!(matches!(
        registry.authorize(&Member, "delete", Some(&model)),
        Err(AuthorizationError::NotFound)
    ));
    assert_eq!(
        registry.inspect(&Auditor, "view", Some(&model)).unwrap(),
        Decision::Deny
    );
    assert_eq!(
        registry
            .inspect(&Member, "view", None::<&Document>)
            .unwrap(),
        Decision::Deny
    );
    assert!(matches!(
        registry.inspect(&Member, "missing", Some(&model)),
        Err(AuthorizationError::InvalidAbility(_))
    ));
    assert!(matches!(
        registry.inspect(&(), "view", Some(&model)),
        Err(AuthorizationError::PolicyNotFound(_))
    ));
    registry.forget::<Document>();
    assert!(!registry.has::<Document>());
}
