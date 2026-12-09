//! `security:check`: what this deployment has switched on, on one screen.
//!
//! A security setting is as invisible when it works as when it does not, so
//! this reads what the application resolved and says what is wrong, what is
//! weaker than it could be, and (with `--verbose`) what was checked and is
//! fine. It exits 1 on a failure, so a deployment can run it as a step. As in
//! LPHP, with three severities:
//!
//! - **fail**: wrong now, in this environment;
//! - **warn**: a real weakness, which somebody may have chosen;
//! - **ok**: checked and fine.
//!
//! Much of what LPHP checks here stops LYNX's boot instead (an unreadable
//! trusted proxy, `openapi.route` in production without a login, webhooks
//! without a cache), so this never sees it.

use std::path::Path;
use std::sync::Arc;

use lynx_console::{Commands, Input};
use lynx_core::{Config, Error, Result};
use lynx_http::HttpApp;
use lynx_routing::Route;
use lynx_security::Maintenance;

const ENGINE: &str = "Engine";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Severity {
    Fail,
    Warn,
    Ok,
}

#[derive(Debug, Clone)]
pub(crate) struct Finding {
    pub severity: Severity,
    pub title: String,
    /// What to do about it. Not shown for what is fine.
    pub detail: String,
}

fn finding(severity: Severity, title: impl Into<String>, detail: impl Into<String>) -> Finding {
    Finding {
        severity,
        title: title.into(),
        detail: detail.into(),
    }
}

fn ok(title: impl Into<String>) -> Finding {
    finding(Severity::Ok, title, "")
}

/// What a route is, as far as these checks care.
pub(crate) struct RouteFacts {
    pub method: String,
    pub path: String,
    pub csrf: bool,
    pub signed: bool,
    pub protected: bool,
    pub limited: bool,
    /// The body this route takes instead of the general limit.
    pub max_body: Option<usize>,
}

impl RouteFacts {
    pub(crate) fn of<H>(route: &Route<H>) -> Self {
        Self {
            method: route.method.to_owned(),
            path: route.path.clone(),
            csrf: route.csrf,
            signed: route.signed,
            protected: route.auth || !route.can.is_empty(),
            limited: matches!(route.rate_limit, Some(Ok(_))),
            max_body: route.max_body,
        }
    }

    fn changes_something(&self) -> bool {
        !matches!(self.method.as_str(), "GET" | "HEAD" | "OPTIONS")
    }

    fn named(&self) -> String {
        format!("{} {}", self.method, self.path)
    }
}

/// Everything there is to say. `public` is the folder of published files.
pub(crate) fn findings(config: &Config, routes: &[RouteFacts], down: bool, public: &Path) -> Vec<Finding> {
    let production = config.str("app.env").unwrap_or("production") == "production";
    let mut all = Vec::new();
    all.extend(maintenance(down));
    all.extend(key(config, production));
    all.extend(csrf(config, routes));
    all.extend(limits(config, routes));
    all.extend(proxies(config));
    all.extend(sessions(config, production));
    all.extend(access(routes));
    all.extend(headers(config, production));
    all.extend(mail(config, production));
    all.extend(commands(config, production));
    all.extend(mcp(config));
    all.extend(webhooks(config));
    all.extend(published(public));
    all
}

fn maintenance(down: bool) -> Vec<Finding> {
    match down {
        true => vec![finding(
            Severity::Warn,
            "The application is down for maintenance.",
            "Every web request gets a 503. `up` brings it back.",
        )],
        false => vec![ok("The application is up.")],
    }
}

fn key(config: &Config, production: bool) -> Vec<Finding> {
    if config.str("security.key").is_none_or(str::is_empty) {
        let severity = if production { Severity::Fail } else { Severity::Warn };
        return vec![finding(
            severity,
            "No application key: CSRF tokens are not signed, signed links cannot be made, nothing can be encrypted.",
            "In production `serve` refuses to start. Set APP_KEY to the output of `security:key`.",
        )];
    }
    let mut found = vec![ok("The application key is set.")];
    let previous = config.strings("security.previous_keys");
    if !previous.is_empty() {
        found.push(finding(
            Severity::Warn,
            format!(
                "{} retired key(s) in security.previous_keys are still accepted.",
                previous.len()
            ),
            "They exist while a key is replaced. Once what they signed or encrypted has expired or been \
             sealed again, remove them: a leaked old key works for as long as it is listed.",
        ));
    }
    found
}

fn csrf(config: &Config, routes: &[RouteFacts]) -> Vec<Finding> {
    if !config.bool("security.csrf.enabled", true) {
        return vec![finding(
            Severity::Fail,
            "CSRF checking is switched off for the whole application (security.csrf.enabled).",
            "Any site can submit any form a logged-in visitor can. Exempt the routes that need it with \
             `.without_csrf()` instead.",
        )];
    }
    let mut found = vec![ok("CSRF is checked on every method that changes something.")];
    if !config.bool("security.csrf.check_origin", true) {
        found.push(finding(
            Severity::Warn,
            "The Origin of unsafe requests is not checked (security.csrf.check_origin).",
            "The token still is, but a second, independent check is gone.",
        ));
    }
    let exempt: Vec<String> = routes
        .iter()
        .filter(|r| !r.csrf && r.changes_something())
        .map(RouteFacts::named)
        .collect();
    if !exempt.is_empty() {
        found.push(ok(format!(
            "{} route(s) opt out of CSRF: {}",
            exempt.len(),
            exempt.join(", ")
        )));
    }
    found
}

fn limits(config: &Config, routes: &[RouteFacts]) -> Vec<Finding> {
    let mut found = Vec::new();
    found.push(match config.str("cache.rate_limits").unwrap_or("local") {
        "shared" => ok("Rate limits are counted in the cache store, shared by every instance."),
        _ => ok("Rate limits are counted in this process: each instance counts on its own."),
    });
    let limited = routes.iter().filter(|r| r.limited).count();
    found.push(match limited {
        0 => finding(
            Severity::Warn,
            "No route declares a rate limit.",
            "Only logins are limited. Add `.rate_limit(\"60/1m\")` to the routes that cost something \
             to call: search, sign-up, anything that sends mail or writes.",
        ),
        n => ok(format!("{n} route(s) declare a rate limit.")),
    });
    if config.bool("auth.throttle.enabled", true) {
        found.push(ok("Password guessing is limited (auth.throttle)."));
    } else {
        found.push(finding(
            Severity::Warn,
            "Password guessing is not limited (auth.throttle.enabled = false).",
            "Anybody can try passwords as fast as the server answers.",
        ));
    }
    let body = config.u64("http.max_body_bytes", 1024 * 1024);
    found.push(ok(format!("Request bodies are capped at {}.", size(body))));
    // Anybody can send each of these that much, and every one in progress is held in memory.
    let large: Vec<String> = routes
        .iter()
        .filter(|r| !r.protected && !r.signed)
        .filter_map(|r| r.max_body.filter(|max| *max as u64 > body).map(|max| (r, max)))
        .map(|(r, max)| format!("{} (up to {})", r.named(), size(max as u64)))
        .collect();
    if !large.is_empty() {
        found.push(finding(
            Severity::Warn,
            format!(
                "{} route(s) take a larger body than http.max_body_bytes and require nobody.",
                large.len()
            ),
            format!(
                "{}. Add `.auth()` unless anybody should be able to upload that much.",
                large.join(", ")
            ),
        ));
    }
    found
}

/// A size for people: `512 KiB`, `20 MiB`.
pub(crate) fn size(bytes: u64) -> String {
    match bytes {
        b if b >= 1024 * 1024 && b % (1024 * 1024) == 0 => format!("{} MiB", b / (1024 * 1024)),
        b if b >= 1024 => format!("{} KiB", b / 1024),
        b => format!("{b} bytes"),
    }
}

fn proxies(config: &Config) -> Vec<Finding> {
    let trusted = config.strings("http.trusted_proxies");
    if trusted.is_empty() {
        return vec![ok(
            "No proxy is trusted, so X-Forwarded-For is ignored. Behind a proxy, every visitor would \
             share its address and its login limit.",
        )];
    }
    let mut found = vec![ok(format!("X-Forwarded-For is believed from: {}", trusted.join(", ")))];
    if config.bool("http.trust_request_ids", false) {
        found.push(ok("Request and correlation ids are taken from those proxies."));
    }
    found
}

fn sessions(config: &Config, production: bool) -> Vec<Finding> {
    let mut found = Vec::new();
    if config.bool("session.cookie.secure", true) {
        found.push(ok("The session cookie is Secure."));
    } else {
        let severity = if production { Severity::Fail } else { Severity::Ok };
        found.push(finding(
            severity,
            "The session cookie is not Secure (session.cookie.secure = false).",
            "A browser sends it over plain HTTP too, where anybody on the way can read the login. \
             Serve over HTTPS and remove the setting.",
        ));
    }
    match config.str("session.cookie.same_site").unwrap_or("Lax") {
        "None" => found.push(finding(
            Severity::Warn,
            "The session cookie is SameSite=None.",
            "It goes with requests other sites make, which only CSRF checks then stand against. \
             Right only for a deliberate cross-site integration.",
        )),
        same_site => found.push(ok(format!("The session cookie is SameSite={same_site}."))),
    }
    let idle = config.u64("session.idle", 7200);
    match config.u64("session.absolute", 7 * 86400) {
        0 => found.push(finding(
            Severity::Warn,
            "Sessions have no absolute lifetime (session.absolute = 0).",
            format!(
                "They end after {idle}s without use, but one kept busy never ends. Set session.absolute \
                 to the seconds a login should never outlive."
            ),
        )),
        absolute => found.push(ok(format!(
            "Sessions end after {idle}s without use, and after {absolute}s in any case."
        ))),
    }
    found
}

fn access(routes: &[RouteFacts]) -> Vec<Finding> {
    let mut found = Vec::new();
    let protected = routes.iter().filter(|r| r.protected).count();
    found.push(match protected {
        0 => finding(
            Severity::Warn,
            "No route requires a login.",
            "Every page is open to anybody. If that is meant, nothing is wrong; if not, add `.auth()` \
             or `.can(..)`.",
        ),
        n => ok(format!("{n} route(s) require a login or a capability.")),
    });
    // A signed link is proof of where a request came from, so it counts.
    let open: Vec<String> = routes
        .iter()
        .filter(|r| r.changes_something() && !r.protected && !r.signed)
        .map(RouteFacts::named)
        .collect();
    found.push(match open.len() {
        0 => ok("Every route that changes something requires somebody."),
        n => finding(
            Severity::Warn,
            format!("{n} route(s) change something and require nobody."),
            format!(
                "{}. Some are meant to be open (a login form has to be); check that all of them are.",
                open.join(", ")
            ),
        ),
    });
    found
}

fn headers(config: &Config, production: bool) -> Vec<Finding> {
    let mut found = Vec::new();
    match config.str("security.headers.csp") {
        Some("") => found.push(finding(
            Severity::Warn,
            "There is no Content-Security-Policy (security.headers.csp = \"\").",
            "It is the best defence against an injected script. Remove the setting for the default \
             policy, or write one naming this application's own sources.",
        )),
        Some(_) => found.push(ok("Every response has the configured Content-Security-Policy.")),
        None => found.push(ok("Pages have the default Content-Security-Policy.")),
    }
    if config.u64("security.headers.hsts_days", 0) > 0 {
        found.push(ok("HSTS is sent over HTTPS."));
    } else if production {
        found.push(finding(
            Severity::Warn,
            "HSTS is not enabled.",
            "Without it a first visit over plain HTTP can be intercepted. Set security.headers.hsts_days \
             once HTTPS is certain: a browser that has seen it refuses HTTP for that long.",
        ));
    }
    found
}

fn mail(config: &Config, production: bool) -> Vec<Finding> {
    let transport = config.str("mail.transport").unwrap_or("log");
    if production && transport != "smtp" {
        return vec![finding(
            Severity::Warn,
            format!("mail.transport is \"{transport}\", so no mail is sent."),
            "Messages are written to the log or kept in memory. If this application sends mail \
             (password resets do), set mail.transport = \"smtp\"; if it sends none, nothing is wrong.",
        )];
    }
    vec![ok(format!("Mail goes out through {transport}."))]
}

fn commands(config: &Config, production: bool) -> Vec<Finding> {
    if !config.bool("system.enabled", true) {
        return vec![ok("Operating-system commands are switched off.")];
    }
    let mut found = Vec::new();
    let listed = config.get("system.commands.allowed").is_some() || config.get("system.commands.scripts").is_some();
    if listed {
        found.push(ok("Operating-system commands are limited to an allowlist."));
    } else {
        found.push(finding(
            if production { Severity::Warn } else { Severity::Ok },
            "Operating-system commands may run any program (no system.commands.allowed).",
            "List the absolute paths this deployment runs (/usr/bin/crontab, /usr/bin/systemctl) in \
             system.commands.allowed, or set system.enabled = false if it runs none.",
        ));
    }
    if config.bool("system.shell.enabled", false) {
        found.push(finding(
            if production { Severity::Warn } else { Severity::Ok },
            "Shell scripts may be run (system.shell.enabled).",
            "A script is a program the allowlist cannot see into. Switch it off unless a module needs it.",
        ));
    }
    found
}

fn mcp(config: &Config) -> Vec<Finding> {
    if !config.bool("mcp.enabled", true) || !config.bool("mcp.http", false) {
        return vec![ok("The HTTP MCP endpoint is off.")];
    }
    if config.str("app.url").is_none_or(str::is_empty) {
        return vec![finding(
            Severity::Warn,
            "The HTTP MCP endpoint checks Origin against the request's own Host.",
            "A page that rebinds its DNS name to this machine chooses that Host. Set app.url, and the \
             Origin is checked against it instead.",
        )];
    }
    let mut found = vec![ok("The HTTP MCP endpoint checks Origin against app.url.")];
    if config.bool("mcp.allow_guests", false) {
        found.push(finding(
            Severity::Warn,
            "The HTTP MCP endpoint lets guests in (mcp.allow_guests).",
            "Anybody who can reach it can use the tools and resources a guest may.",
        ));
    }
    found
}

fn webhooks(config: &Config) -> Vec<Finding> {
    let sources = config
        .get("webhooks.sources")
        .and_then(serde_json::Value::as_object)
        .map_or(0, serde_json::Map::len);
    if sources == 0 {
        return vec![ok("No webhook sources are configured.")];
    }
    match config.str("cache.store").unwrap_or("memory") {
        "memory" => vec![finding(
            Severity::Warn,
            "Webhook deliveries are remembered in memory.",
            "A restart forgets them, and with more than one instance each remembers its own: a replayed \
             delivery can then be taken for new. Set cache.store = \"database\".",
        )],
        _ => vec![ok(format!(
            "{sources} webhook source(s); deliveries are remembered in the cache store."
        ))],
    }
}

// What has no business being in a folder anybody can download from.
fn secret_looking(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let extension = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    name.starts_with(".env")
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || matches!(
            extension,
            "pem" | "key" | "p12" | "pfx" | "sqlite" | "sqlite3" | "db" | "sql" | "bak" | "log"
        )
}

fn published(public: &Path) -> Vec<Finding> {
    let mut found = Vec::new();
    let mut pending = vec![public.to_path_buf()];
    let mut seen = 0usize;
    while let Some(folder) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            // Enough to look at; a folder this large is a finding of its own.
            if seen > 100_000 {
                return vec![finding(
                    Severity::Warn,
                    "The published folder holds over 100,000 entries; not all were checked.",
                    "",
                )];
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                pending.push(path);
            } else if secret_looking(&entry.file_name().to_string_lossy()) {
                let shown = path.strip_prefix(public).unwrap_or(&path).display().to_string();
                found.push(finding(
                    Severity::Fail,
                    format!(
                        "A file anybody can download looks private: {}",
                        shown.replace('\\', "/")
                    ),
                    "Everything in public/assets is served to anybody who asks for it. Move it out.",
                ));
            }
        }
    }
    if found.is_empty() {
        found.push(ok("Nothing in public/assets looks private."));
    }
    found
}

pub(crate) fn command(commands: &mut Commands, http: Arc<HttpApp>, public: &Path) -> Result<()> {
    let public = public.to_path_buf();
    commands
        .add(
            "security:check",
            ENGINE,
            move |input: Input, config: Arc<Config>, maintenance: Arc<Maintenance>| {
                let routes: Vec<RouteFacts> = http.router().routes().iter().map(RouteFacts::of).collect();
                let public = public.clone();
                async move {
                    let found = findings(&config, &routes, maintenance.is_down(), &public);
                    report(&config, &found, input.flag("verbose"))
                }
            },
        )?
        .describe("Say what this deployment has switched on, and what is wrong or weak.")
        .about("Checks keys, CSRF, limits, sessions, access, headers, mail, commands and published files. Exits 1 if anything fails.")
        .flag("verbose", Some('v'))
        .about("Also list what was checked and is fine.");
    Ok(())
}

fn report(config: &Config, found: &[Finding], verbose: bool) -> Result<()> {
    println!("Security");
    println!("  environment  {}", config.str("app.env").unwrap_or("production"));
    println!();
    let (mut failed, mut warned) = (0, 0);
    for item in found {
        let label = match item.severity {
            Severity::Fail => "FAIL",
            Severity::Warn => "WARN",
            Severity::Ok if verbose => "ok  ",
            Severity::Ok => continue,
        };
        println!("  {label}  {}", item.title);
        if item.severity != Severity::Ok && !item.detail.is_empty() {
            println!("        {}", item.detail);
        }
        failed += usize::from(item.severity == Severity::Fail);
        warned += usize::from(item.severity == Severity::Warn);
    }
    println!();
    if failed > 0 {
        return Err(Error::internal(format!("{failed} problem(s), {warned} warning(s)")));
    }
    match warned {
        0 => println!("Nothing to report."),
        n => println!("{n} warning(s). Nothing is wrong; something could be stronger."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(method: &str, path: &str) -> RouteFacts {
        RouteFacts {
            method: method.to_owned(),
            path: path.to_owned(),
            csrf: true,
            signed: false,
            protected: false,
            limited: false,
            max_body: None,
        }
    }

    fn config(settings: &[(&str, serde_json::Value)]) -> Config {
        let mut config = Config::default();
        for (key, value) in settings {
            config.set(key, value.clone());
        }
        config
    }

    fn titles(found: &[Finding], severity: Severity) -> Vec<String> {
        found
            .iter()
            .filter(|f| f.severity == severity)
            .map(|f| f.title.clone())
            .collect()
    }

    fn folder() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("lynx-security-check-{}", std::process::id()))
    }

    // A published folder that does not exist: nothing in it to find.
    fn nothing() -> std::path::PathBuf {
        folder().join("absent")
    }

    #[test]
    fn a_bare_production_deployment_fails_on_its_key_and_warns_about_the_rest() {
        let routes = [route("GET", "/"), route("POST", "/subscribe")];
        let found = findings(&config(&[]), &routes, false, &nothing());
        let failed = titles(&found, Severity::Fail);
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert!(failed[0].starts_with("No application key"));
        let warned = titles(&found, Severity::Warn).join("\n");
        for expected in [
            "No route declares a rate limit.",
            "No route requires a login.",
            "1 route(s) change something and require nobody.",
            "HSTS is not enabled.",
            "mail.transport is \"log\", so no mail is sent.",
            "Operating-system commands may run any program",
        ] {
            assert!(warned.contains(expected), "{expected} missing from:\n{warned}");
        }
    }

    #[test]
    fn an_open_route_that_takes_more_than_the_general_limit_is_named() {
        let mut upload = route("POST", "/upload");
        upload.max_body = Some(20 * 1024 * 1024);
        let mut small = route("POST", "/note");
        small.max_body = Some(1024);
        let mut owned = route("POST", "/avatar");
        owned.max_body = Some(8 * 1024 * 1024);
        owned.protected = true;
        let found = findings(&config(&[]), &[upload, small, owned], false, &nothing());
        let warned = titles(&found, Severity::Warn).join(
            "
",
        );
        assert!(warned.contains("1 route(s) take a larger body"), "{warned}");
        let detail = found.iter().find(|f| f.title.contains("larger body")).unwrap();
        assert!(
            detail.detail.contains("POST /upload (up to 20 MiB)"),
            "{}",
            detail.detail
        );
        assert!(!detail.detail.contains("/note") && !detail.detail.contains("/avatar"));
        assert_eq!(size(1024 * 1024), "1 MiB");
        assert_eq!(size(1536 * 1024), "1536 KiB");
    }

    #[test]
    fn a_careful_deployment_has_nothing_to_report() {
        let settings = config(&[
            ("security.key", "base64:abc".into()),
            ("security.headers.hsts_days", 30.into()),
            ("mail.transport", "smtp".into()),
            ("system.commands.allowed", serde_json::json!(["/usr/bin/crontab"])),
        ]);
        let mut subscribe = route("POST", "/notes");
        subscribe.protected = true;
        subscribe.limited = true;
        let mut unsubscribe = route("POST", "/unsubscribe/{id}");
        unsubscribe.signed = true;
        let found = findings(
            &settings,
            &[route("GET", "/"), subscribe, unsubscribe],
            false,
            &nothing(),
        );
        let problems: Vec<&Finding> = found.iter().filter(|f| f.severity != Severity::Ok).collect();
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn switched_off_protections_are_named() {
        let settings = config(&[
            ("app.env", "development".into()),
            ("security.csrf.enabled", false.into()),
            ("session.cookie.same_site", "None".into()),
            ("session.absolute", 0.into()),
            ("auth.throttle.enabled", false.into()),
            ("security.headers.csp", "".into()),
            ("mcp.http", true.into()),
            ("webhooks.sources.stripe", serde_json::json!({})),
            ("security.previous_keys", serde_json::json!(["old"])),
            ("security.key", "base64:abc".into()),
        ]);
        let found = findings(&settings, &[], true, &nothing());
        assert_eq!(
            titles(&found, Severity::Fail),
            ["CSRF checking is switched off for the whole application (security.csrf.enabled)."]
        );
        let warned = titles(&found, Severity::Warn).join("\n");
        for expected in [
            "down for maintenance",
            "1 retired key(s)",
            "Password guessing is not limited",
            "SameSite=None",
            "no absolute lifetime",
            "no Content-Security-Policy",
            "request's own Host",
            "remembered in memory",
        ] {
            assert!(warned.contains(expected), "{expected} missing from:\n{warned}");
        }
        // Not production: no HSTS or mail warning.
        assert!(
            !warned.contains("HSTS") && !warned.contains("mail.transport"),
            "{warned}"
        );
    }

    #[test]
    fn a_private_looking_published_file_fails() {
        let public = folder().join("published");
        std::fs::create_dir_all(public.join("css")).unwrap();
        std::fs::write(public.join("css/site.css"), "body {}").unwrap();
        std::fs::write(public.join(".env"), "APP_KEY=x").unwrap();
        std::fs::write(public.join("css/backup.sql"), "--").unwrap();
        let mut failed = titles(&published(&public), Severity::Fail);
        failed.sort();
        assert_eq!(
            failed,
            [
                "A file anybody can download looks private: .env",
                "A file anybody can download looks private: css/backup.sql",
            ]
        );
        std::fs::remove_dir_all(&public).unwrap();
    }
}
