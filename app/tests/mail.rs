//! A request that sends a mail, through a booted application.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use lynx::{
    Booted, Config, Embedded, Engine, MAIL_SENT, Mail, Mailer, Method, ModuleContext, Request, Response, header,
};

static SENT: AtomicUsize = AtomicUsize::new(0);

fn probe(m: &mut ModuleContext) {
    m.embedded(Embedded {
        templates: vec![
            ("emails/hello", "<a href=\"{{ url('hello') }}\">{{ name }}</a>"),
            ("emails/hello.txt", "{{ name }}: {{ url('hello') }}?a=1&b=2"),
        ],
        ..Embedded::default()
    });
    m.hooks(|h| {
        h.on(MAIL_SENT, 10, |_, sent| {
            assert_eq!(sent.recipients, ["ana@example.com"]);
            SENT.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    });
    m.routes(|r| {
        r.get("/hello", |request: Request, mailer: Arc<Mailer>| async move {
            let mail = Mail::new()
                .to("ana@example.com")
                .subject("Hello")
                .view("@Probe/emails/hello", serde_json::json!({ "name": "A&B" }));
            mailer.send(&request.ctx, mail).await?;
            Ok(Response::text("sent"))
        })
        .name("hello");
    });
}

#[tokio::test]
async fn a_handler_sends_what_its_module_templates_say() {
    let mut config = Config::default();
    config.set("database.connections.default.url", "sqlite::memory:");
    config.set("mail.transport", "memory");
    config.set("mail.from.address", "app@example.com");
    config.set("mail.from.name", "The App");
    let booted: Booted = Engine::new(config, "no-such-directory")
        .module("Probe", probe)
        .boot()
        .unwrap();

    let response = booted.http.handle(Request::new(Method::GET, "/hello").unwrap()).await;

    assert_eq!(response.status, 200);
    // Sending is no business of the browser's: no token, no cookie.
    assert!(response.headers.get(header::SET_COOKIE).is_none());
    let kept = booted.services.get::<Mailer>().unwrap().kept();
    assert_eq!(kept.len(), 1);
    assert!(
        kept[0].raw.contains("From: \"The App\" <app@example.com>"),
        "{}",
        kept[0].raw
    );
    assert_eq!(kept[0].html.as_deref(), Some("<a href=\"/hello\">A&amp;B</a>"));
    assert_eq!(kept[0].text.as_deref(), Some("A&B: /hello?a=1&b=2"));
    assert_eq!(SENT.load(Ordering::SeqCst), 1);
}
