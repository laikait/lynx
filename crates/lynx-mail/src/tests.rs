use std::collections::HashMap;
use std::path::PathBuf;

use lynx_template::Slots;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::*;

fn config(values: &[(&str, &str)]) -> Config {
    let mut config = Config::default();
    config.set("mail.from.address", "app@example.com");
    for (key, value) in values {
        config.set(key, *value);
    }
    config
}

fn mailer_with(config: &Config, filters: Filters) -> Mailer {
    let embedded = HashMap::from([
        ("Shop/emails/receipt".to_owned(), "<p>Hello {{ name }}</p>"),
        (
            "Shop/emails/receipt.txt".to_owned(),
            "Hello {{ name }}, see {{ url(\"receipt\") }}",
        ),
        ("Shop/emails/html_only".to_owned(), "<p>{{ name }}</p>"),
    ]);
    let mut views = Views::new(PathBuf::from("no-such-directory"), &[], embedded, Slots::default()).unwrap();
    views.link_with(Arc::new(|_, _| Ok("/receipt?a=1&b=2".to_owned())));
    Mailer::new(
        MailSettings::from_config(config).unwrap(),
        Arc::new(views),
        Arc::new(Hooks::default()),
        Arc::new(filters),
    )
}

fn memory() -> Mailer {
    mailer_with(&config(&[("mail.transport", "memory")]), Filters::default())
}

fn note() -> Mail {
    Mail::new().to("ana@example.com").subject("Hi").text("Hello")
}

async fn send(mailer: &Mailer, mail: Mail) -> Result<Option<String>> {
    mailer.send(&RequestContext::new(), mail).await
}

#[tokio::test]
async fn a_message_carries_who_what_and_files_but_never_names_the_blind_copies() {
    let mailer = memory();
    let mail = Mail::new()
        .to_named("ana@example.com", "Ana <evil@example.com>, Zoë")
        .cc("bo@example.com")
        .bcc("hidden@example.com")
        .reply_to("help@example.com")
        .subject("Räkning")
        .header("List-Unsubscribe", "<https://example.com/off>")
        .text("plain")
        .html("<p>rich</p>")
        .attach("bill.pdf", "application/pdf", b"%PDF-1.7".to_vec());

    let id = send(&mailer, mail).await.unwrap().unwrap();

    let kept = mailer.kept();
    let one = &kept[0];
    assert_eq!(one.message_id, id);
    assert!(id.ends_with("@example.com>"), "{id}");
    assert_eq!(one.from, "app@example.com");
    assert_eq!(
        one.recipients,
        ["ana@example.com", "bo@example.com", "hidden@example.com"]
    );
    let raw = &one.raw;
    for part in [
        "multipart/mixed",
        "multipart/alternative",
        "bill.pdf",
        "List-Unsubscribe: <https://example.com/off>",
        "Reply-To: help@example.com",
        "Subject: =?utf-8?",
    ] {
        assert!(raw.contains(part), "{part} is missing from:\n{raw}");
    }
    assert!(!raw.contains("hidden@example.com"), "{raw}");
    // The name stays a name: one recipient, written encoded or quoted.
    assert!(!raw.contains("To: Ana <evil@example.com>"), "{raw}");
}

#[tokio::test]
async fn what_could_add_a_header_or_an_address_is_refused() {
    let mailer = memory();
    for mail in [
        note().subject("Hi\r\nBcc: evil@example.com"),
        note().to_named("bo@example.com", "Bo\nBcc: evil@example.com"),
        note().to("bo@example.com, evil@example.com"),
        note().to("Bo <bo@example.com>"),
        note().to("bo@example.com\r\nRCPT TO:<evil@example.com>"),
        note().from("nobody"),
        note().header("Bcc", "evil@example.com"),
        note().header("Content-Type", "text/html"),
        note().header("X-A: b\r\nBcc", "evil@example.com"),
        note().header("X-A", "b\r\nBcc: evil@example.com"),
        note().attach("a\r\nb", "text/plain", "x"),
        note().attach("a", "not a type", "x"),
        Mail::new().subject("Nobody").text("x"),
        Mail::new().to("ana@example.com").subject("Nothing"),
    ] {
        let refused = send(&mailer, mail).await;
        assert!(refused.is_err(), "{:?}", mailer.kept().last().map(|m| m.raw.clone()));
    }
    assert!(mailer.kept().is_empty());
}

#[tokio::test]
async fn a_view_gives_html_and_plain_text_that_is_not_escaped() {
    let mailer = memory();
    let data = serde_json::json!({ "name": "O'Brien & <co>" });
    let to = || Mail::new().to("ana@example.com").subject("Receipt");

    send(&mailer, to().view("@Shop/emails/receipt", &data)).await.unwrap();
    send(&mailer, to().view("@Shop/emails/html_only", &data)).await.unwrap();
    assert!(send(&mailer, to().view("@Shop/emails/missing", &data)).await.is_err());

    let kept = mailer.kept();
    assert_eq!(
        kept[0].html.as_deref(),
        Some("<p>Hello O&#x27;Brien &amp; &lt;co&gt;</p>")
    );
    assert_eq!(
        kept[0].text.as_deref(),
        Some("Hello O'Brien & <co>, see /receipt?a=1&b=2")
    );
    assert_eq!(kept[1].text, None);
    assert_eq!(kept.len(), 2);
}

#[tokio::test]
async fn a_filter_may_change_a_mail_or_stop_it() {
    let mut filters = Filters::default();
    filters
        .add(MAIL_MESSAGE, 10, "Test", |_, mail: Option<Mail>| {
            Ok(mail.filter(|m| !m.recipients().contains(&"gone@example.com")).map(|m| {
                let subject = format!("[staging] {}", m.subject_line());
                m.subject(subject)
            }))
        })
        .unwrap();
    let mailer = mailer_with(&config(&[("mail.transport", "memory")]), filters);

    assert!(send(&mailer, note()).await.unwrap().is_some());
    assert!(send(&mailer, note().to("gone@example.com")).await.unwrap().is_none());

    let kept = mailer.kept();
    assert_eq!((kept.len(), kept[0].subject.as_str()), (1, "[staging] Hi"));
}

#[test]
fn settings_that_cannot_work_stop_the_boot() {
    let smtp = |more: &[(&str, &str)]| {
        let mut values = vec![("mail.transport", "smtp")];
        values.extend_from_slice(more);
        MailSettings::from_config(&config(&values))
    };
    assert!(smtp(&[]).is_ok());
    assert!(smtp(&[("mail.smtp.encryption", "ssl")]).is_ok());
    assert!(smtp(&[("mail.smtp.encryption", "starttls")]).is_err());
    assert!(smtp(&[("mail.smtp.username", "u")]).is_err());
    let clear = |host: &str| {
        smtp(&[
            ("mail.smtp.encryption", "none"),
            ("mail.smtp.host", host),
            ("mail.smtp.username", "u"),
            ("mail.smtp.password", "p"),
        ])
    };
    assert!(clear("127.0.0.1").is_ok());
    assert!(clear("localhost").is_ok());
    assert!(clear("mail.example.com").is_err());
    assert!(clear("127.example.com").is_err());
    assert!(MailSettings::from_config(&config(&[("mail.transport", "sendmail")])).is_err());
    assert!(MailSettings::from_config(&config(&[("mail.from.address", "x")])).is_err());
}

// Enough of a mail server to see what a client says to it.
async fn server(listener: TcpListener) -> Vec<String> {
    let (stream, _) = listener.accept().await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let mut heard = Vec::new();
    write.write_all(b"220 test\r\n").await.unwrap();
    let mut data = false;
    while let Ok(Some(line)) = lines.next_line().await {
        heard.push(line.clone());
        let answer: &[u8] = if data {
            if line != "." {
                continue;
            }
            data = false;
            b"250 taken\r\n"
        } else if line.starts_with("EHLO") {
            b"250-test\r\n250 AUTH PLAIN LOGIN\r\n"
        } else if line.starts_with("AUTH") {
            b"235 ok\r\n"
        } else if line == "DATA" {
            data = true;
            b"354 go on\r\n"
        } else if line == "QUIT" {
            b"221 bye\r\n"
        } else {
            b"250 ok\r\n"
        };
        if write.write_all(answer).await.is_err() || line == "QUIT" {
            break;
        }
    }
    heard
}

async fn smtp_mailer(encryption: &str) -> (Mailer, tokio::task::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut config = config(&[
        ("mail.transport", "smtp"),
        ("mail.smtp.encryption", encryption),
        ("mail.smtp.username", "user"),
        ("mail.smtp.password", "secret"),
    ]);
    config.set("mail.smtp.port", port);
    config.set("mail.smtp.timeout", 10);
    (mailer_with(&config, Filters::default()), tokio::spawn(server(listener)))
}

#[tokio::test]
async fn smtp_logs_in_names_every_recipient_and_a_dot_does_not_end_the_message() {
    let (mailer, heard) = smtp_mailer("none").await;
    let mail = note()
        .bcc("hidden@example.com")
        .text("first\r\n.\r\nRCPT TO:<evil@example.com>\r\nlast");

    send(&mailer, mail).await.unwrap();
    // The connection is closed once the client is dropped, if QUIT was not sent.
    drop(mailer);

    let heard = heard.await.unwrap();
    let said = |start: &str| heard.iter().any(|line| line.starts_with(start));
    assert!(said("AUTH "), "{heard:?}");
    assert!(said("MAIL FROM:<app@example.com>"), "{heard:?}");
    assert!(said("RCPT TO:<ana@example.com>"), "{heard:?}");
    assert!(said("RCPT TO:<hidden@example.com>"), "{heard:?}");
    // Doubled on the wire, so what follows it stays inside the message.
    assert!(heard.contains(&"..".to_owned()), "{heard:?}");
    let ends = heard.iter().filter(|line| *line == ".").count();
    assert_eq!(ends, 1, "{heard:?}");
}

#[tokio::test]
async fn a_server_without_starttls_never_hears_the_password() {
    let (mailer, heard) = smtp_mailer("tls").await;

    assert!(send(&mailer, note()).await.is_err());
    drop(mailer);

    let heard = heard.await.unwrap();
    assert!(
        !heard
            .iter()
            .any(|line| line.starts_with("AUTH") || line.starts_with("MAIL")),
        "{heard:?}"
    );
}
