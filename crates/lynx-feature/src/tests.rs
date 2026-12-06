use super::*;

fn flags(entries: &[(&str, Value)]) -> Result<Flags> {
    let mut config = Config::default();
    for (name, rule) in entries {
        config.set(&format!("features.{name}"), rule.clone());
    }
    Flags::from_config(&config)
}

fn person(id: &str, roles: &[&str]) -> Identity {
    Identity {
        id: id.to_owned(),
        name: id.to_owned(),
        roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        ..Identity::default()
    }
}

#[test]
fn a_flag_is_on_off_or_rules_and_one_nobody_wrote_is_off() {
    let f = flags(&[
        ("dark-mode", Value::Bool(true)),
        ("old-search", Value::Bool(false)),
        ("beta", serde_json::json!({ "accounts": ["7", 9], "roles": ["staff"] })),
    ])
    .unwrap();
    let (ada, guest) = (person("1", &[]), Identity::guest());
    assert!(f.says("dark-mode", &ada) && f.says("dark-mode", &guest));
    assert!(!f.says("old-search", &ada));
    assert!(!f.says("never-written", &ada));
    assert!(f.has("beta") && !f.has("never-written"));

    assert!(!f.says("beta", &ada));
    assert!(f.says("beta", &person("7", &[])));
    assert!(f.says("beta", &person("9", &[])));
    assert!(f.says("beta", &person("2", &["staff"])));
    // A role the provider keeps counts as well as one a module declares.
    let mut kept = person("3", &[]);
    kept.stored_roles.insert("staff".to_owned(), Vec::new());
    assert!(f.says("beta", &kept));
    // A guest is in by role only: there is no id to list.
    assert!(!f.says("beta", &guest));
    let mut staff_guest = Identity::guest();
    staff_guest.roles.push("staff".to_owned());
    assert!(f.says("beta", &staff_guest));
}

#[test]
fn a_percentage_is_stable_grows_by_adding_and_never_includes_guests() {
    let ids: Vec<String> = (1..=2000).map(|n| n.to_string()).collect();
    let share = |name: &str, percent: u8| -> Vec<bool> {
        let f = flags(&[(name, serde_json::json!({ "percent": percent }))]).unwrap();
        ids.iter().map(|id| f.says(name, &person(id, &[]))).collect()
    };
    let (ten, thirty) = (share("a", 10), share("a", 30));
    // The same answer each time, and everyone in at 10% is in at 30%.
    assert_eq!(ten, share("a", 10));
    assert!(ten.iter().zip(&thirty).all(|(low, high)| !low || *high));
    let count = |v: &[bool]| v.iter().filter(|b| **b).count();
    // About a tenth and about three tenths, give or take.
    assert!((140..=260).contains(&count(&ten)), "{}", count(&ten));
    assert!((520..=680).contains(&count(&thirty)), "{}", count(&thirty));
    // Another flag reaches other people.
    assert_ne!(ten, share("b", 10));
    // 0 is nobody, 100 everybody who is signed in, and never a guest.
    assert_eq!(count(&share("a", 0)), 0);
    assert_eq!(count(&share("a", 100)), 2000);
    let f = flags(&[("a", serde_json::json!({ "percent": 100 }))]).unwrap();
    assert!(!f.says("a", &Identity::guest()));
}

#[test]
fn the_bucket_is_the_same_everywhere() {
    // Fixed, so that a person does not move when the code changes. LPHP computes the
    // same number, so nobody changes sides in a move from it.
    assert_eq!(bucket("new-checkout", "42"), 48);
    assert!(bucket("x", "y") < 100);
}

#[test]
fn rules_that_do_not_parse_stop_the_boot() {
    for (what, rule) in [
        ("a string", serde_json::json!("yes")),
        ("a number", serde_json::json!(1)),
        ("an unknown rule", serde_json::json!({ "role": ["staff"] })),
        ("percent too big", serde_json::json!({ "percent": 120 })),
        ("percent negative", serde_json::json!({ "percent": -1 })),
        ("percent fraction", serde_json::json!({ "percent": 10.5 })),
        ("roles a string", serde_json::json!({ "roles": "staff" })),
        ("roles of tables", serde_json::json!({ "roles": [{ "a": 1 }] })),
    ] {
        assert!(flags(&[("f", rule)]).is_err(), "{what}");
    }
    assert!(flags(&[("a b", Value::Bool(true))]).is_err());
    let mut config = Config::default();
    config.set("features", "on");
    assert!(Flags::from_config(&config).is_err());
    // The message says which flag, not what was in it.
    let message = flags(&[("f", serde_json::json!({ "roles": "secret-value" }))])
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("\"f\"") && !message.contains("secret-value"),
        "{message}"
    );
}
