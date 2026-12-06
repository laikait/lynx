use http::Method;
use http::header::{COOKIE, LOCATION, SET_COOKIE};
use lynx_http::Cookies;

use super::*;

const SECRET: &str = "preview-2026-10-25-abc";

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("lynx-maintenance-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    folder
}

fn maintenance(name: &str) -> Maintenance {
    Maintenance::new(folder(name).join("runtime/maintenance.json"), true)
}

fn from(address: &str, target: &str, cookie: Option<&str>) -> Request {
    let mut request = Request::new(Method::GET, target).unwrap();
    request.ctx.set_client_ip(address.parse().unwrap());
    if let Some(cookie) = cookie {
        request.headers.insert(COOKIE, HeaderValue::from_str(cookie).unwrap());
        request.ctx.insert(Cookies::parse(&request.headers));
    }
    request
}

fn status(response: Option<Response>) -> Option<u16> {
    response.map(|r| r.status.as_u16())
}

fn cookie_of(response: &Response) -> String {
    let header = response.headers.get(SET_COOKIE).unwrap().to_str().unwrap();
    header.split(';').next().unwrap().to_owned()
}

#[test]
fn up_unless_told_otherwise_and_down_until_brought_up() {
    let m = maintenance("cycle");
    assert!(!m.is_down());
    assert_eq!(status(m.intercept(&from("203.0.113.1", "/", None))), None);

    let down = m.down(120, "Back at 14:00", &[], None).unwrap();
    assert_eq!((down.retry, down.bypass), (120, None));
    assert!(m.is_down());
    let response = m.intercept(&from("203.0.113.1", "/page", None)).unwrap();
    assert_eq!(response.status.as_u16(), 503);
    assert_eq!(response.headers.get(RETRY_AFTER).unwrap(), "120");
    assert_eq!(response.body.as_ref(), b"503 Back at 14:00");

    // Another process reads the same file.
    let other = Maintenance::new(m.file(), true);
    assert_eq!(status(other.intercept(&from("203.0.113.1", "/", None))), Some(503));

    assert!(m.up().unwrap());
    assert!(!m.up().unwrap(), "it was not down");
    assert_eq!(status(m.intercept(&from("203.0.113.1", "/", None))), None);
    let _ = std::fs::remove_dir_all(m.file().parent().unwrap().parent().unwrap());
}

#[test]
fn an_api_client_gets_json_and_no_retry_after_when_it_is_zero() {
    let m = maintenance("json");
    m.down(0, "", &[], None).unwrap();
    let mut request = from("203.0.113.1", "/api", None);
    request
        .headers
        .insert(http::header::ACCEPT, HeaderValue::from_static("application/json"));
    let response = m.intercept(&request).unwrap();
    assert!(response.headers.get(RETRY_AFTER).is_none());
    let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    assert_eq!(body["status"], 503);
    assert_eq!(body["message"], "The application is down for maintenance.");
}

#[test]
fn listed_addresses_get_in_and_nobody_else() {
    let m = maintenance("allow");
    m.down(
        60,
        "",
        &["198.51.100.7".into(), "10.0.0.0/8".into(), "2001:db8::/32".into()],
        None,
    )
    .unwrap();
    for ok in ["198.51.100.7", "10.1.2.3", "2001:db8::5"] {
        assert_eq!(status(m.intercept(&from(ok, "/", None))), None, "{ok}");
    }
    for no in ["198.51.100.8", "11.0.0.1", "2001:db9::1"] {
        assert_eq!(status(m.intercept(&from(no, "/", None))), Some(503), "{no}");
    }
    // An address nobody knows is not on the list.
    assert_eq!(status(m.intercept(&Request::new(Method::GET, "/").unwrap())), Some(503));
    // What cannot be read is refused when going down.
    assert!(m.down(60, "", &["not an address".into()], None).is_err());
    assert!(
        m.down(60, "", &["0.0.0.0/0".into()], None).is_err(),
        "everybody is no list"
    );
}

#[test]
fn the_bypass_link_sets_a_cookie_and_leaves_the_rest_of_the_url_alone() {
    let m = maintenance("bypass");
    let down = m.down(60, "", &[], Some(SECRET)).unwrap();
    assert_eq!(down.bypass.as_deref(), Some("/?lynx_bypass=preview-2026-10-25-abc"));

    let response = m
        .intercept(&from(
            "203.0.113.1",
            &format!("/admin/users?a=1&lynx_bypass={SECRET}&b=x+y"),
            None,
        ))
        .unwrap();
    assert_eq!(response.status.as_u16(), 303);
    assert_eq!(response.headers.get(LOCATION).unwrap(), "/admin/users?a=1&b=x+y");
    let set = response.headers.get(SET_COOKIE).unwrap().to_str().unwrap();
    assert!(
        set.starts_with("lynx_maintenance=") && set.contains("HttpOnly") && set.contains("Secure"),
        "{set}"
    );
    assert!(!set.contains(SECRET), "{set}");

    let cookie = cookie_of(&response);
    assert_eq!(
        status(m.intercept(&from("203.0.113.1", "/admin/users", Some(&cookie)))),
        None
    );
    let forged = "lynx_maintenance=0000";
    assert_eq!(status(m.intercept(&from("203.0.113.1", "/", Some(forged)))), Some(503));
    // A wrong secret is no bypass.
    assert_eq!(
        status(m.intercept(&from("203.0.113.1", "/?lynx_bypass=wrong", None))),
        Some(503)
    );

    // The cookie is for this secret: after a `down` with another, it is no use.
    m.down(60, "", &[], Some("another-secret-123456")).unwrap();
    assert_eq!(status(m.intercept(&from("203.0.113.1", "/", Some(&cookie)))), Some(503));
}

#[test]
fn the_redirect_cannot_be_made_to_leave_the_site() {
    let m = maintenance("redirect");
    m.down(60, "", &[], Some(SECRET)).unwrap();
    for path in [
        "//evil.example/x",
        "/\\evil.example",
        "///evil.example",
        "/%2Fevil.example",
        "/a b/é?",
    ] {
        let target = format!(
            "{path}{}lynx_bypass={SECRET}",
            if path.contains('?') { "" } else { "?" }
        );
        let response = m.intercept(&from("203.0.113.1", &target, None)).unwrap();
        let location = response.headers.get(LOCATION).unwrap().to_str().unwrap();
        assert!(
            location.starts_with('/') && !location.starts_with("//") && !location.contains('\\'),
            "{path} -> {location}"
        );
        assert!(location.is_ascii(), "{location}");
    }
}

#[test]
fn guesses_are_counted_and_stop_the_right_secret_too() {
    let m = maintenance("guesses");
    m.down(60, "", &[], Some(SECRET)).unwrap();
    let guess = |from_address: &str, secret: &str| {
        status(m.intercept(&from(from_address, &format!("/?lynx_bypass={secret}"), None)))
    };
    for _ in 0..10 {
        assert_eq!(guess("203.0.113.1", "wrong"), Some(503));
    }
    // The page does not say whether this one would have been right.
    assert_eq!(guess("203.0.113.1", SECRET), Some(503));
    // Another address is another count, and the right secret forgives its own.
    assert_eq!(guess("203.0.113.2", "wrong"), Some(503));
    assert_eq!(guess("203.0.113.2", SECRET), Some(303));
    for _ in 0..9 {
        assert_eq!(guess("203.0.113.2", "wrong"), Some(503));
    }
    assert_eq!(guess("203.0.113.2", SECRET), Some(303));
}

#[test]
fn a_secret_that_could_be_guessed_is_refused() {
    let m = maintenance("short");
    assert!(m.down(60, "", &[], Some("short")).is_err());
    assert!(!m.is_down());
    // None and empty are no secret.
    m.down(60, "", &[], Some("")).unwrap();
    assert_eq!(
        status(m.intercept(&from("203.0.113.1", "/?lynx_bypass=", None))),
        Some(503)
    );
}

#[test]
fn a_file_that_cannot_be_read_still_means_down() {
    let m = maintenance("broken");
    std::fs::create_dir_all(m.file().parent().unwrap()).unwrap();
    std::fs::write(m.file(), "{ not json").unwrap();
    assert_eq!(status(m.intercept(&from("203.0.113.1", "/", None))), Some(503));
    // A file naming an address that is no address does not let everybody in.
    std::fs::write(
        m.file(),
        r#"{"since":1,"retry":5,"message":"","allow":["bogus","0.0.0.0/0"],"secret":null}"#,
    )
    .unwrap();
    let again = Maintenance::new(m.file(), true);
    assert_eq!(status(again.intercept(&from("203.0.113.1", "/", None))), Some(503));
}
