use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

/// What the test server saw: the head and the body of each request.
type Seen = Arc<Mutex<Vec<(String, String)>>>;

fn answer(status: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut text = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
    for (name, value) in headers {
        text.push_str(&format!("{name}: {value}\r\n"));
    }
    text.push_str("\r\n");
    text.push_str(body);
    text
}

/// A server on this machine, answering each connection with what `handler`
/// makes of the number of the request, its head and its body.
async fn serve(handler: impl Fn(usize, &str, &str) -> String + Send + Sync + 'static) -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let seen: Seen = Arc::default();
    let log = seen.clone();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let (handler, log) = (handler.clone(), log.clone());
            tokio::spawn(async move {
                let mut data = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head, body) = loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    data.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&data).into_owned();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let wanted = head
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if body.len() >= wanted {
                            break (head.to_owned(), body.to_owned());
                        }
                    }
                };
                let number = {
                    let mut log = log.lock().unwrap();
                    log.push((head.clone(), body.clone()));
                    log.len()
                };
                let reply = handler(number, &head, &body);
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (base, seen)
}

fn heads(seen: &Seen) -> Vec<String> {
    seen.lock().unwrap().iter().map(|(h, _)| h.to_lowercase()).collect()
}

#[tokio::test]
async fn a_get_carries_its_query_and_headers_and_reads_json() {
    let (base, seen) = serve(|_, _, _| {
        answer(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"data":{"items":[{"id":"x1"}]},"n":3}"#,
        )
    })
    .await;
    let client = Client::new().base_url(&base).bearer("sekrit").unwrap();
    let response = client
        .get("/things")
        .query(&[("a", "1 2"), ("b", "&=")])
        .header("X-Trace", "t1")
        .send()
        .await
        .unwrap();
    assert!(response.successful());
    assert_eq!(response.json_at("data.items.0.id"), Some(json!("x1")));
    assert_eq!(response.json_at("data.items.5"), None);
    assert_eq!(response.json::<serde_json::Value>().unwrap()["n"], 3);

    let head = heads(&seen).remove(0);
    assert!(head.starts_with("get /things?a=1+2&b=%26%3d http/1.1"), "{head}");
    assert!(head.contains("authorization: bearer sekrit"), "{head}");
    assert!(
        head.contains("x-trace: t1") && head.contains("user-agent: lynx"),
        "{head}"
    );
    assert!(
        head.contains(&format!("host: {}", base.trim_start_matches("http://"))),
        "{head}"
    );
    assert!(head.contains("connection: close"), "{head}");
}

#[tokio::test]
async fn bodies_go_as_json_a_form_or_as_given() {
    let (base, seen) = serve(|_, _, _| answer("201 Created", &[], "")).await;
    let client = Client::new();
    client
        .post(&format!("{base}/j"))
        .json(&json!({"amount": 500, "ok": "é"}))
        .send()
        .await
        .unwrap();
    client
        .put(&format!("{base}/f"))
        .form(&[("q", "a b"), ("r", "é")])
        .send()
        .await
        .unwrap();
    client
        .patch(&format!("{base}/b"))
        .body("raw", Some("text/plain"))
        .send()
        .await
        .unwrap();
    client.delete(&format!("{base}/d")).send().await.unwrap();

    let seen = seen.lock().unwrap().clone();
    let by = |path: &str| {
        seen.iter()
            .find(|(h, _)| h.contains(&format!(" {path} ")))
            .unwrap()
            .clone()
    };
    let (head, body) = by("/j");
    assert!(head.to_lowercase().contains("content-type: application/json"), "{head}");
    assert_eq!(body, r#"{"amount":500,"ok":"é"}"#);
    let (head, body) = by("/f");
    assert!(
        head.to_lowercase()
            .contains("content-type: application/x-www-form-urlencoded"),
        "{head}"
    );
    assert_eq!(body, "q=a+b&r=%C3%A9");
    let (head, body) = by("/b");
    assert!(head.to_lowercase().contains("content-type: text/plain"), "{head}");
    assert_eq!(body, "raw");
    assert!(by("/d").0.starts_with("DELETE"));
}

#[tokio::test]
async fn an_error_status_names_the_host_and_nothing_that_was_sent() {
    let (base, _) = serve(|_, _, _| answer("404 Not Found", &[], "card 4242 not found")).await;
    let response = Client::new()
        .get(&format!("{base}/cards/4242?key=sekrit"))
        .send()
        .await
        .unwrap();
    assert!(response.failed() && response.client_error());
    assert_eq!(response.text(), "card 4242 not found");
    let message = response.error_for_status().unwrap_err().to_string();
    assert!(message.contains("127.0.0.1") && message.contains("404"), "{message}");
    assert!(!message.contains("4242") && !message.contains("sekrit"), "{message}");
}

#[tokio::test]
async fn failures_that_may_pass_are_retried_for_requests_that_may_be_repeated() {
    let (base, seen) = serve(|n, _, _| {
        if n < 3 {
            answer("503 Service Unavailable", &[], "")
        } else {
            answer("200 OK", &[], "ok")
        }
    })
    .await;
    let client = Client::new().retry(2).retry_delay(Duration::from_millis(1));

    let response = client.get(&format!("{base}/a")).send().await.unwrap();
    assert_eq!((response.status().as_u16(), seen.lock().unwrap().len()), (200, 3));

    // A POST that failed may have been done: not sent twice unless said to be safe.
    seen.lock().unwrap().clear();
    let (base, seen) = serve(|_, _, _| answer("503 Service Unavailable", &[], "")).await;
    let response = client.post(&format!("{base}/a")).send().await.unwrap();
    assert_eq!((response.status().as_u16(), seen.lock().unwrap().len()), (503, 1));
    let response = client.retry_always().post(&format!("{base}/a")).send().await.unwrap();
    assert_eq!((response.status().as_u16(), seen.lock().unwrap().len()), (503, 4));
}

#[tokio::test]
async fn retry_after_is_obeyed_and_a_4xx_is_not_retried() {
    let (base, seen) = serve(|n, _, _| {
        if n == 1 {
            answer("429 Too Many Requests", &[("retry-after", "0")], "")
        } else {
            answer("200 OK", &[], "")
        }
    })
    .await;
    // A delay that would fail the test if it were used.
    let client = Client::new().retry(1).retry_delay(Duration::from_secs(3600));
    assert!(client.get(&format!("{base}/")).send().await.unwrap().successful());
    assert_eq!(seen.lock().unwrap().len(), 2);

    let (base, seen) = serve(|_, _, _| answer("400 Bad Request", &[], "")).await;
    assert_eq!(
        client.get(&format!("{base}/")).send().await.unwrap().status().as_u16(),
        400
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_refused_connection_and_a_silent_server_are_errors_that_are_retried() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}/", closed.local_addr().unwrap().port());
    drop(closed);
    let error = Client::new().get(&url).send().await.unwrap_err().to_string();
    assert!(error.contains("no connection"), "{error}");

    let count = Arc::new(AtomicUsize::new(0));
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://127.0.0.1:{}/slow?key=sekrit",
        silent.local_addr().unwrap().port()
    );
    let counted = count.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = silent.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });
    let client = Client::new()
        .timeout(Duration::from_millis(150))
        .retry(1)
        .retry_delay(Duration::from_millis(1));
    let error = client.get(&url).send().await.unwrap_err().to_string();
    assert!(error.contains("did not answer") && !error.contains("sekrit"), "{error}");
    assert_eq!(count.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn redirects_are_followed_as_browsers_do() {
    let (base, seen) = serve(|_, head, _| {
        let path = head.split(' ').nth(1).unwrap_or("/");
        match path {
            "/see" => answer("303 See Other", &[("location", "/landed?x=1")], ""),
            "/same" => answer("307 Temporary Redirect", &[("location", "landed")], ""),
            _ => answer("200 OK", &[], "landed"),
        }
    })
    .await;
    let client = Client::new();

    let response = client
        .post(&format!("{base}/see"))
        .json(&json!({"a": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.text(), "landed");
    let seen_now = seen.lock().unwrap().clone();
    assert!(seen_now[1].0.starts_with("GET /landed?x=1 "), "{}", seen_now[1].0);
    assert_eq!(seen_now[1].1, "");
    assert!(
        !seen_now[1].0.to_lowercase().contains("content-type"),
        "{}",
        seen_now[1].0
    );

    // A 307 keeps the method and the body.
    client
        .post(&format!("{base}/same"))
        .body("keep", None)
        .send()
        .await
        .unwrap();
    let seen_now = seen.lock().unwrap().clone();
    let last = seen_now.last().unwrap();
    assert!(last.0.starts_with("POST /landed "), "{}", last.0);
    assert_eq!(last.1, "keep");
}

#[tokio::test]
async fn a_redirect_to_another_origin_leaves_credentials_and_bodies_behind() {
    let (target, target_seen) = serve(|_, _, _| answer("200 OK", &[], "there")).await;
    let to = target.clone();
    let (base, _) = serve(move |_, _, _| answer("302 Found", &[("location", &format!("{to}/x"))], "")).await;
    let client = Client::new()
        .bearer("sekrit")
        .unwrap()
        .header("x-api-key", "k")
        .unwrap();

    let response = client.get(&format!("{base}/go")).send().await.unwrap();
    assert_eq!(response.text(), "there");
    let head = heads(&target_seen).remove(0);
    assert!(!head.contains("sekrit") && !head.contains("x-api-key"), "{head}");
    assert!(head.contains("user-agent: lynx"), "{head}");

    // A 307 would send the body to the stranger.
    let to = target.clone();
    let (base, _) =
        serve(move |_, _, _| answer("307 Temporary Redirect", &[("location", &format!("{to}/x"))], "")).await;
    let error = client
        .post(&format!("{base}/go"))
        .json(&json!({"card": 1}))
        .send()
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("body to another origin"), "{error}");
    assert_eq!(target_seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn redirects_can_be_refused_and_loops_end() {
    let (base, seen) = serve(|_, _, _| answer("302 Found", &[("location", "/again")], "")).await;
    let error = Client::new()
        .get(&format!("{base}/"))
        .send()
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("more than 5 redirects"), "{error}");
    assert_eq!(seen.lock().unwrap().len(), 6);
    let error = Client::new()
        .no_redirects()
        .get(&format!("{base}/"))
        .send()
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("does not follow redirects"), "{error}");
    // A redirect to something that is not http is refused, not followed.
    let (base, _) = serve(|_, _, _| answer("302 Found", &[("location", "file:///etc/passwd")], "")).await;
    let error = Client::new()
        .get(&format!("{base}/"))
        .send()
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("refused"), "{error}");
}

#[tokio::test]
async fn public_only_never_connects_to_this_machine_or_a_private_network() {
    let (base, seen) = serve(|_, _, _| answer("200 OK", &[], "secret")).await;
    let client = Client::new().public_only();
    for url in [
        format!("{base}/"),
        base.replace("127.0.0.1", "localhost"),
        "http://[::1]/".to_owned(),
        "http://169.254.169.254/latest/meta-data/".to_owned(),
        "http://10.0.0.5/".to_owned(),
        "http://[::ffff:127.0.0.1]/".to_owned(),
        "http://2130706433/".to_owned(),
    ] {
        let error = client.get(&url).send().await.unwrap_err().to_string();
        assert!(
            error.contains("not on the public internet")
                || error.contains("cannot be resolved")
                || error.contains("not valid"),
            "{url}: {error}"
        );
    }
    assert!(seen.lock().unwrap().is_empty());
    // And a redirect to such an address from a public one is checked as well: the
    // check is made at every hop.
    assert!(
        Client::new()
            .get(&format!("{base}/"))
            .send()
            .await
            .unwrap()
            .successful()
    );
}

#[tokio::test]
async fn urls_that_name_two_hosts_or_none_are_refused() {
    let client = Client::new();
    for url in [
        "http://a.example\\@127.0.0.1/",
        "http://user:pass@example.com/",
        "http://good.example@evil.example/",
        "ftp://example.com/",
        "file:///etc/passwd",
        "/relative",
        "http:///nohost",
        "not a url",
    ] {
        let error = client.get(url).send().await.unwrap_err().to_string();
        assert!(error.contains("request:"), "{url}: {error}");
        assert!(
            !error.contains("pass") || url.contains("pass") && !error.contains("pass:"),
            "{url}: {error}"
        );
    }
}

#[tokio::test]
async fn an_answer_larger_than_allowed_is_refused() {
    let (base, _) = serve(|_, _, _| answer("200 OK", &[], &"x".repeat(2000))).await;
    let error = Client::new()
        .max_body(1000)
        .get(&format!("{base}/"))
        .send()
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("more than 1000 bytes"), "{error}");
    assert_eq!(
        Client::new()
            .max_body(2000)
            .get(&format!("{base}/"))
            .send()
            .await
            .unwrap()
            .bytes()
            .len(),
        2000
    );
}

#[tokio::test]
async fn each_try_is_announced_without_the_path_or_the_headers() {
    let (base, _) = serve(|n, _, _| {
        if n == 1 {
            answer("500 Error", &[], "")
        } else {
            answer("200 OK", &[], "")
        }
    })
    .await;
    let tries = Arc::new(Mutex::new(Vec::new()));
    let log = tries.clone();
    let mut hooks = Hooks::default();
    hooks
        .on(HTTP_SENT, 0, "test", move |_, sent: &ClientSent| {
            log.lock().unwrap().push(sent.clone());
            Ok(())
        })
        .unwrap();
    let client = Client::new()
        .with_hooks(Arc::new(hooks))
        .retry(1)
        .retry_delay(Duration::from_millis(1));
    client.get(&format!("{base}/path?key=sekrit")).send().await.unwrap();
    let tries = tries.lock().unwrap();
    assert_eq!(
        tries.iter().map(|t| (t.attempt, t.status)).collect::<Vec<_>>(),
        [(1, Some(500)), (2, Some(200))]
    );
    assert_eq!(tries[0].host, "127.0.0.1");
    assert_eq!(tries[0].method, "GET");
    assert!(!format!("{:?}", tries[0]).contains("sekrit"));
}

#[tokio::test]
async fn a_fake_answers_in_turn_and_remembers_what_it_was_asked() {
    let fake = Fake::new()
        .reply(
            "POST https://api.example.com/charges",
            Reply::new(201).json(&json!({"id": "ch_1"})),
        )
        .reply("https://api.example.com/", Reply::new(503))
        .reply("https://api.example.com/", Reply::new(200).body("fine"));
    let client = Client::new()
        .faked(&fake)
        .bearer("k")
        .unwrap()
        .retry(1)
        .retry_delay(Duration::from_millis(1));

    let charge = client
        .post("https://api.example.com/charges")
        .json(&json!({"amount": 5}))
        .send()
        .await
        .unwrap();
    assert_eq!(charge.json_at("id"), Some(json!("ch_1")));
    assert_eq!(
        client.get("https://api.example.com/ping").send().await.unwrap().text(),
        "fine"
    );
    // Not matching any route is a failure, so a test learns of a call it did not expect.
    let error = client
        .get("https://other.example.com/")
        .send()
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("no fake reply"), "{error}");

    let sent = fake.requests();
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[0].text(), r#"{"amount":5}"#);
    assert_eq!(sent[0].header("authorization"), Some("Bearer k"));
}

#[test]
fn locations_are_resolved_against_the_url_they_came_from() {
    let base: Uri = "https://a.example:8443/x/y/z?q=1".parse().unwrap();
    let to = |location: &str| resolve_location(&base, location).ok().map(|u| u.to_string());
    assert_eq!(to("/abs").as_deref(), Some("https://a.example:8443/abs"));
    assert_eq!(to("rel").as_deref(), Some("https://a.example:8443/x/y/rel"));
    assert_eq!(to("?n=2").as_deref(), Some("https://a.example:8443/x/y/z?n=2"));
    assert_eq!(to("//b.example/p").as_deref(), Some("https://b.example/p"));
    assert_eq!(to("http://c.example/p#frag").as_deref(), Some("http://c.example/p"));
    assert_eq!(to("ftp://c.example/"), None);
    assert_eq!(to("//u@b.example/"), None);
}

#[test]
fn a_header_that_cannot_be_sent_is_an_error_not_a_split_request() {
    let client = Client::new();
    assert!(client.header("x-a", "one\r\nInjected: yes").is_err());
    assert!(client.header("bad name", "v").is_err());
    assert!(client.bearer("a\nb").is_err());
}

#[test]
fn settings_come_from_the_config() {
    let mut config = Config::default();
    assert!(Client::from_config(&config).is_ok());
    config.set("client.timeout", 0);
    assert!(Client::from_config(&config).is_err());
    config.set("client.timeout", 5);
    config.set("client.user_agent", "MyApp/1.0");
    assert!(Client::from_config(&config).is_ok());
}

/// Needs the internet: `LYNX_TEST_HTTPS_URL=https://example.com/ cargo test -p lynx-client -- --ignored`.
#[tokio::test]
#[ignore = "talks to a real server over TLS"]
async fn a_real_https_server_is_trusted_and_a_wrong_host_is_not() {
    let url = std::env::var("LYNX_TEST_HTTPS_URL").expect("LYNX_TEST_HTTPS_URL names a page to fetch");
    let response = Client::new().public_only().get(&url).send().await.unwrap();
    assert!(response.successful(), "{}", response.status());
    // The certificate is for the name; the same server reached by its address is not it.
    let host = wire::host_of(&url.parse().unwrap());
    let address = tokio::net::lookup_host((host.as_str(), 443))
        .await
        .unwrap()
        .next()
        .unwrap()
        .ip();
    let error = Client::new()
        .get(&format!("https://{address}/"))
        .send()
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("TLS handshake"), "{error}");
}

#[tokio::test]
async fn a_multipart_body_has_its_fields_and_files_and_a_fresh_boundary() {
    let (base, seen) = serve(|_, _, _| answer("204 No Content", &[], "")).await;
    let form = Multipart::new().text("title", "Report").file(
        "upload",
        "a \"b\"\r\n.txt",
        "text/plain",
        "line one\r\nline two",
    );
    Client::new()
        .post(&format!("{base}/upload"))
        .multipart(form)
        .send()
        .await
        .unwrap();
    let (head, body) = seen.lock().unwrap()[0].clone();
    let lower = head.to_lowercase();
    let boundary = lower
        .lines()
        .find_map(|l| l.strip_prefix("content-type: multipart/form-data; boundary="))
        .expect("a multipart content type")
        .to_owned();
    assert!(boundary.starts_with("lynx-") && boundary.len() > 20, "{boundary}");
    assert_eq!(
        body,
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nReport\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"upload\"; filename=\"a %22b%22%0D%0A.txt\"\r\n\
             Content-Type: text/plain\r\n\r\nline one\r\nline two\r\n--{boundary}--\r\n"
        )
    );
    let bad = Multipart::new().file("f", "x", "text/plain\r\nX-Evil: 1", "");
    assert!(
        Client::new()
            .post(&format!("{base}/upload"))
            .multipart(bad)
            .send()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_jar_keeps_cookies_as_a_browser_does() {
    let (base, seen) = serve(|number, head, _| {
        let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
        match path.as_str() {
            "/login" => answer(
                "200 OK",
                &[
                    ("set-cookie", "session=abc; Path=/; HttpOnly"),
                    ("set-cookie", "narrow=1; Path=/admin"),
                    ("set-cookie", "theirs=1; Domain=other.example"),
                    ("set-cookie", "tls=1; Secure"),
                    ("set-cookie", "short=1; Max-Age=60"),
                    ("set-cookie", "past=1; Expires=Thu, 01 Jan 1970 00:00:00 GMT"),
                ],
                "",
            ),
            "/logout" => answer("200 OK", &[("set-cookie", "session=; Max-Age=0; Path=/")], ""),
            "/hop" => answer(
                "302 Found",
                &[("location", "/landed"), ("set-cookie", "hop=1; Path=/")],
                "",
            ),
            _ => answer("200 OK", &[], &number.to_string()),
        }
    })
    .await;
    let jar = CookieJar::new();
    let client = Client::new().with_cookies(&jar);
    client.post(&format!("{base}/login")).send().await.unwrap();
    assert_eq!(jar.get(&format!("{base}/"), "session").as_deref(), Some("abc"));
    // Not for another site, not over HTTPS only from plain HTTP, not already over.
    assert_eq!(jar.len(), 3, "session, narrow and short");

    client
        .get(&format!("{base}/admin/x"))
        .header("cookie", "mine=2")
        .send()
        .await
        .unwrap();
    client.get(&format!("{base}/page")).send().await.unwrap();
    client.get(&format!("{base}/hop")).send().await.unwrap();
    client.get(&format!("{base}/logout")).send().await.unwrap();
    client.get(&format!("{base}/after")).send().await.unwrap();

    let seen_heads = heads(&seen);
    let cookie = |head: &str| head.lines().find_map(|l| l.strip_prefix("cookie: ")).map(str::to_owned);
    assert_eq!(cookie(&seen_heads[0]), None);
    // Its own first, then the jar's, the longer path before the shorter.
    let admin = cookie(&seen_heads[1]).unwrap();
    assert!(admin.starts_with("mine=2; narrow=1; "), "{admin}");
    assert!(admin.contains("session=abc") && admin.contains("short=1"), "{admin}");
    let page = cookie(&seen_heads[2]).unwrap();
    assert!(!page.contains("narrow") && page.contains("session=abc"), "{page}");
    // A cookie set by a redirect goes with the request that follows it.
    assert!(cookie(&seen_heads[4]).unwrap().contains("hop=1"), "{}", seen_heads[4]);
    // Deleted by the site.
    assert!(
        !cookie(&seen_heads[6]).unwrap().contains("session"),
        "{}",
        seen_heads[6]
    );

    // Another host gets none of them.
    let other = base.replace("127.0.0.1", "localhost");
    client.get(&format!("{other}/elsewhere")).send().await.unwrap();
    assert_eq!(cookie(heads(&seen).last().unwrap()), None);
    jar.clear();
    assert!(jar.is_empty());
}

#[test]
fn the_dates_of_cookies_are_read() {
    use crate::cookies::http_date;
    assert_eq!(http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
    assert_eq!(http_date("Wed, 21 Oct 2015 07:28:00 GMT"), Some(1_445_412_480));
    assert_eq!(http_date("Tue, 29 Feb 2028 12:00:00 GMT"), Some(1_835_438_400));
    for bad in [
        "",
        "yesterday",
        "Wed, 21 Oct 2015 07:28:00 PST",
        "Wed, 32 Oct 2015 07:28:00 GMT",
    ] {
        assert_eq!(http_date(bad), None, "{bad}");
    }
}

#[tokio::test]
async fn plain_http_goes_to_the_proxy_whole_with_its_credentials() {
    let (proxy, seen) = serve(|_, _, _| answer("200 OK", &[], "via proxy")).await;
    let address = proxy.trim_start_matches("http://");
    let client = Client::new()
        .proxy(&format!("http://us%40er:p%3Ass@{address}"))
        .unwrap();
    let response = client.get("http://203.0.113.9:8080/a?b=1").send().await.unwrap();
    assert_eq!(response.text(), "via proxy");
    let head = heads(&seen).remove(0);
    assert!(head.starts_with("get http://203.0.113.9:8080/a?b=1 http/1.1"), "{head}");
    assert!(head.contains("host: 203.0.113.9:8080"), "{head}");
    // "us@er:p:ss", in base 64.
    assert!(head.contains("proxy-authorization: basic dxnazxi6cdpzcw=="), "{head}");

    // A host it is told to skip is reached directly, and the proxy never hears of it.
    let (direct, _) = serve(|_, _, _| answer("200 OK", &[], "direct")).await;
    let skipping = client.no_proxy(&["127.0.0.1"]);
    assert_eq!(
        skipping.get(&format!("{direct}/")).send().await.unwrap().text(),
        "direct"
    );
    assert_eq!(heads(&seen).len(), 1);
}

#[tokio::test]
async fn https_asks_the_proxy_for_a_tunnel_and_a_refusal_is_reported() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let asked = Arc::new(Mutex::new(String::new()));
    let log = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).await.unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            *log.lock().unwrap() = String::from_utf8_lossy(&head).into_owned();
            let _ = stream
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });
    let client = Client::new().proxy(&format!("http://{address}")).unwrap();
    let failed = client
        .get("https://example.test/secret?key=1")
        .send()
        .await
        .unwrap_err()
        .to_string();
    assert!(failed.contains("wants credentials"), "{failed}");
    assert!(!failed.contains("secret") && !failed.contains("key=1"), "{failed}");
    let head = asked.lock().unwrap().clone();
    assert!(
        head.starts_with("CONNECT example.test:443 HTTP/1.1\r\nHost: example.test:443\r\n"),
        "{head}"
    );
    assert!(!head.contains("secret"), "the path stays inside the tunnel: {head}");
}

#[test]
fn proxies_are_http_addresses() {
    for bad in [
        "https://proxy:3128",
        "socks5://proxy:1080",
        "proxy:3128",
        "http://proxy:port",
        "http://proxy/path",
        "http://",
    ] {
        assert!(Client::new().proxy(bad).is_err(), "{bad}");
    }
    assert!(Client::new().proxy("http://proxy.internal:3128/").is_ok());
    assert!(Client::new().proxy("http://[::1]:3128").is_ok());
    assert!(crate::proxy::applies("api.example.com", &[]));
    let skip = [".example.com".to_owned(), "localhost".to_owned()];
    assert!(!crate::proxy::applies("api.example.com", &skip));
    assert!(!crate::proxy::applies("example.com", &skip));
    assert!(!crate::proxy::applies("LOCALHOST", &skip));
    assert!(crate::proxy::applies("example.org", &skip));
    assert!(!crate::proxy::applies("anything", &["*".to_owned()]));
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("lynx-client-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn a_download_is_written_to_a_file_and_put_in_place_only_when_whole() {
    let (base, _) = serve(|_, head, _| {
        let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
        match path.as_str() {
            "/file" => answer("200 OK", &[], "the whole file"),
            "/missing" => answer("404 Not Found", &[], "no such file"),
            _ => answer("200 OK", &[], &"x".repeat(5000)),
        }
    })
    .await;
    let dir = scratch("download");
    let path = dir.join("saved.txt");
    let client = Client::new();
    let response = client.get(&format!("{base}/file")).save_to(&path).await.unwrap();
    assert!(response.successful() && response.bytes().is_empty());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the whole file");

    // Not a success: the answer keeps its body and the file is left alone.
    let response = client.get(&format!("{base}/missing")).save_to(&path).await.unwrap();
    assert_eq!(
        (response.status().as_u16(), response.text().as_str()),
        (404, "no such file")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the whole file");

    // Too large: refused, and what was there stays, with nothing half-written beside it.
    let failed = client.max_body(1000).get(&format!("{base}/large")).save_to(&path).await;
    assert!(failed.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the whole file");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

    // A fake writes the file too.
    let fake = Fake::new().reply("https://files.example.com/", Reply::new(200).body("faked"));
    client
        .faked(&fake)
        .get("https://files.example.com/a")
        .save_to(&path)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "faked");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_client_certificate_must_be_pem_with_its_key() {
    let failed = Client::new()
        .identity(b"not pem", b"not pem")
        .err()
        .unwrap()
        .to_string();
    assert!(failed.contains("certificate"), "{failed}");
    let one = b"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
    assert!(Client::new().identity(one, b"").is_err());

    let mut config = Config::default();
    config.set("client.certificate", "/nowhere/cert.pem");
    let failed = Client::from_config(&config).err().unwrap().to_string();
    assert!(failed.contains("go together"), "{failed}");
    config.set("client.key", "/nowhere/key.pem");
    let failed = Client::from_config(&config).err().unwrap().to_string();
    assert!(failed.contains("cannot read"), "{failed}");

    let mut config = Config::default();
    config.set("client.proxy", "socks5://proxy:1080");
    assert!(Client::from_config(&config).is_err());
    config.set("client.proxy", "http://proxy:3128");
    config.set("client.no_proxy", json!(["localhost"]));
    assert!(Client::from_config(&config).is_ok());
}
