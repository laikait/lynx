//! Static files: which are published, the URLs that name them, and their delivery.
//!
//! | URL | Files |
//! |---|---|
//! | `/assets/core/…` | `public/assets/` |
//! | `/assets/template/…` | `templates/assets/` |
//! | `/assets/template/<theme>/…` | `templates/<theme>/assets/` |
//! | `/assets/module/<Module>/…` | the module's `assets/`, compiled in |
//!
//! A file is delivered only if every part of its name is plain, its extension is
//! listed in [`content_type`], and it is really inside the published folder.
//! Files read from disk are kept in memory until their size or time changes.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use bytes::Bytes;
use http::header::{
    ACCEPT_RANGES, ALLOW, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, HeaderValue, IF_NONE_MATCH,
    X_CONTENT_TYPE_OPTIONS,
};
use http::{Method, StatusCode};
use lynx_core::{Config, Error, Result};
use lynx_http::{ASSET_PREFIX, Request, Response};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use sha2::{Digest, Sha256};

const MANIFEST: &str = "manifest.json";
const MAX_LENGTH: usize = 1024;
const MAX_DEPTH: usize = 16;
const DEFAULT_MAX_BYTES: u64 = 16 * 1024 * 1024;
const YEAR: u64 = 365 * 86400;

// All but what a path segment may hold as it is.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

/// A module's files as `(path under assets/, contents)`.
pub type ModuleFiles = Vec<(&'static str, &'static [u8])>;

/// The type a file is sent as. This is also the list of what may be served:
/// anything else, HTML included, is not an asset.
pub fn content_type(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let (_, extension) = name.rsplit_once('.')?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "css" => "text/css; charset=UTF-8",
        "js" | "mjs" => "text/javascript; charset=UTF-8",
        "map" | "json" => "application/json; charset=UTF-8",
        "xml" => "application/xml; charset=UTF-8",
        "txt" => "text/plain; charset=UTF-8",
        "csv" => "text/csv; charset=UTF-8",
        "svg" => "image/svg+xml; charset=UTF-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/vnd.microsoft.icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "weba" => "audio/webm",
        _ => return None,
    })
}

// Every part starts with a letter, digit or `_`, which rules out `..`, dot files,
// backslashes, drive letters and absolute paths.
fn is_plain(path: &str) -> bool {
    let segment = |part: &str| {
        part.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    path.len() <= MAX_LENGTH && path.split('/').count() <= MAX_DEPTH && path.split('/').all(segment)
}

#[derive(Clone)]
struct File {
    bytes: Bytes,
    // Of the contents, in hex.
    hash: String,
}

impl File {
    fn new(bytes: Bytes) -> Self {
        let digest = Sha256::digest(&bytes);
        let hash = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
        Self { bytes, hash }
    }
}

struct Cached {
    size: u64,
    modified: Option<SystemTime>,
    file: File,
}

// Where one namespace's files are.
enum Source<'a> {
    Disk(PathBuf),
    Compiled(&'a HashMap<&'static str, File>),
}

/// The published files. A service: handlers take `Arc<Assets>` to build URLs.
pub struct Assets {
    /// `assets.url`, without a trailing slash.
    base: String,
    public: Option<PathBuf>,
    templates: PathBuf,
    themes: Vec<String>,
    modules: HashMap<&'static str, HashMap<&'static str, File>>,
    versioned: bool,
    manifests: bool,
    max_age: u64,
    max_bytes: u64,
    // Outside production a URL for a file that is not there is an error.
    strict: bool,
    cache: Mutex<HashMap<PathBuf, Cached>>,
}

impl Assets {
    /// `public` is the application's own folder, `templates` the one holding
    /// `assets/` and the themes.
    pub fn new(
        config: &Config,
        public: Option<PathBuf>,
        templates: PathBuf,
        modules: Vec<(&'static str, ModuleFiles)>,
    ) -> Result<Self> {
        let versioned = match config.get("assets.versioning").map(|v| v.as_str()) {
            None | Some(Some("content")) => true,
            Some(Some("none")) => false,
            Some(_) => return Err(Error::boot("assets.versioning must be \"content\" or \"none\"")),
        };
        let number = |key: &str, default: u64| match config.get(key) {
            None => Ok(default),
            Some(value) => value
                .as_u64()
                .ok_or_else(|| Error::boot(format!("{key} must be a whole number"))),
        };
        // Files are served by this application, under its base path, unless something
        // else (a CDN) is said to serve them.
        let own = config.base_path()?;
        let base = match config.get("assets.url") {
            None => own.as_str(),
            Some(url) => url.as_str().ok_or_else(|| Error::boot("assets.url must be a string"))?,
        };
        let compiled = |files: ModuleFiles| {
            files
                .into_iter()
                .map(|(path, bytes)| (path, File::new(Bytes::from_static(bytes))))
                .collect()
        };
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            public,
            templates,
            themes: config.strings("templates.themes"),
            modules: modules
                .into_iter()
                .filter(|(_, files)| !files.is_empty())
                .map(|(module, files)| (module, compiled(files)))
                .collect(),
            versioned,
            manifests: config.bool("assets.manifests", true),
            max_age: number("assets.max_age", YEAR)?,
            max_bytes: number("assets.max_bytes", DEFAULT_MAX_BYTES)?,
            strict: config.str("app.env").unwrap_or("production") != "production",
            cache: Mutex::default(),
        })
    }

    /// The URL of one of the application's files, `css/app.css`, or of a
    /// module's, `@Notes/css/notes.css`.
    pub fn url(&self, name: &str) -> Result<String> {
        match name.strip_prefix('@') {
            Some(rest) => {
                let (module, path) = rest.split_once('/').unwrap_or((rest, ""));
                let source = self.modules.get(module).map(Source::Compiled);
                self.link(&format!("module/{module}"), source, path)
            }
            None => {
                let source = self.public.clone().map(Source::Disk);
                self.link("core", source, name)
            }
        }
    }

    /// The URL of a file in `templates/assets/`, or in a theme's own. A theme's
    /// files never fall back to the site's.
    pub fn template_url(&self, theme: Option<&str>, path: &str) -> Result<String> {
        match theme {
            Some(theme) => {
                let source = self.theme(theme).map(Source::Disk);
                self.link(&format!("template/{theme}"), source, path)
            }
            None => {
                let source = Source::Disk(self.templates.join("assets"));
                self.link("template", Some(source), path)
            }
        }
    }

    fn theme(&self, name: &str) -> Option<PathBuf> {
        let listed = self.themes.iter().any(|t| t == name);
        listed.then(|| self.templates.join(name).join("assets"))
    }

    fn link(&self, prefix: &str, source: Option<Source<'_>>, path: &str) -> Result<String> {
        let built = match &source {
            Some(source) if self.manifests => self.manifest(source)?.remove(path),
            _ => None,
        };
        let target = built.as_deref().unwrap_or(path);
        let file = source.as_ref().and_then(|source| self.find(source, target));
        if file.is_none() && self.strict {
            return Err(Error::internal(format!("there is no asset \"{prefix}/{target}\"")));
        }
        let encoded: Vec<String> = format!("{prefix}/{target}")
            .split('/')
            .map(|part| utf8_percent_encode(part, SEGMENT).to_string())
            .collect();
        let url = format!("{}{ASSET_PREFIX}/{}", self.base, encoded.join("/"));
        // A built name already says which contents it has.
        Ok(match file {
            Some(file) if self.versioned && built.is_none() => format!("{url}?v={}", &file.hash[..8]),
            _ => url,
        })
    }

    // The one way from a name to contents.
    fn find(&self, source: &Source<'_>, path: &str) -> Option<File> {
        if !is_plain(path) || content_type(path).is_none() {
            return None;
        }
        match source {
            Source::Compiled(files) => files.get(path).cloned(),
            Source::Disk(root) => self.read(root, path),
        }
    }

    fn read(&self, root: &Path, path: &str) -> Option<File> {
        let candidate = root.join(path);
        // Canonical on both sides, so a link that leads out of the folder is refused.
        let real = candidate.canonicalize().ok()?;
        if !real.starts_with(root.canonicalize().ok()?) {
            return None;
        }
        let metadata = real.metadata().ok().filter(std::fs::Metadata::is_file)?;
        let (size, modified) = (metadata.len(), metadata.modified().ok());
        if size > self.max_bytes {
            tracing::warn!(file = %candidate.display(), size, "asset is larger than assets.max_bytes");
            return None;
        }
        let cache = || self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = cache().get(&real)
            && cached.size == size
            && cached.modified == modified
        {
            return Some(cached.file.clone());
        }
        let mut contents = Vec::new();
        let read = std::fs::File::open(&real)
            .and_then(|file| file.take(self.max_bytes.saturating_add(1)).read_to_end(&mut contents));
        if let Err(error) = read {
            tracing::warn!(file = %candidate.display(), %error, "asset cannot be read");
            return None;
        }
        if contents.len() as u64 > self.max_bytes {
            return None;
        }
        let file = File::new(contents.into());
        let cached = Cached {
            size,
            modified,
            file: file.clone(),
        };
        cache().insert(real, cached);
        Some(file)
    }

    // A bundler's names: `{"js/app.js": "js/app.9c81.js"}` or `{"path": ..}` values.
    fn manifest(&self, source: &Source<'_>) -> Result<HashMap<String, String>> {
        let Some(file) = self.find(source, MANIFEST) else {
            return Ok(HashMap::new());
        };
        let entries: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&file.bytes)
            .map_err(|e| Error::internal(format!("an asset manifest is not a JSON object: {e}")))?;
        Ok(entries
            .into_iter()
            .filter_map(|(name, target)| {
                let target = target.as_str().or_else(|| target.get("path")?.as_str())?;
                Some((name, target.to_owned()))
            })
            .collect())
    }

    // The namespace and file a request path names.
    fn locate<'p>(&self, path: &'p str) -> Option<(Source<'_>, &'p str)> {
        let rest = path.strip_prefix(ASSET_PREFIX)?.strip_prefix('/')?;
        let (kind, rest) = rest.split_once('/')?;
        match kind {
            "core" => Some((Source::Disk(self.public.clone()?), rest)),
            "module" => {
                let (module, rest) = rest.split_once('/')?;
                Some((Source::Compiled(self.modules.get(module)?), rest))
            }
            "template" => {
                // The longest listed theme wins; otherwise it is the site's own.
                let theme = self
                    .themes
                    .iter()
                    .filter(|t| rest.strip_prefix(t.as_str()).is_some_and(|r| r.starts_with('/')))
                    .max_by_key(|t| t.len());
                match theme {
                    Some(theme) => Some((Source::Disk(self.theme(theme)?), &rest[theme.len() + 1..])),
                    None => Some((Source::Disk(self.templates.join("assets")), rest)),
                }
            }
            _ => None,
        }
    }

    /// Answers a request under `/assets/`. Reads files, so call it where
    /// blocking is allowed.
    pub fn serve(&self, request: &Request) -> Response {
        if request.method != Method::GET && request.method != Method::HEAD {
            return refusal(StatusCode::METHOD_NOT_ALLOWED, "405 Method Not Allowed")
                .with_header(ALLOW, HeaderValue::from_static("GET, HEAD"));
        }
        let found = self.locate(&request.path).and_then(|(source, path)| {
            let file = self.find(&source, path)?;
            // Only asked of an unversioned URL.
            let built = || {
                self.manifests
                    && self
                        .manifest(&source)
                        .is_ok_and(|entries| entries.values().any(|target| target == path))
            };
            let versioned = request.query_value("v").is_some_and(|v| !v.is_empty()) || built();
            Some((file, content_type(path)?, versioned))
        });
        // Every refusal looks the same, whatever was wrong with the name.
        let Some((file, kind, versioned)) = found else {
            return refusal(StatusCode::NOT_FOUND, "404 Not Found");
        };

        let etag = format!("\"{}\"", file.hash);
        let fresh = request
            .headers
            .get_all(IF_NONE_MATCH)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .map(str::trim)
            .any(|v| v == "*" || v.strip_prefix("W/").unwrap_or(v) == etag);
        // "Immutable" is said of the URL: other contents get another version.
        let caching = match versioned {
            true => format!("public, max-age={}, immutable", self.max_age),
            false => "public, max-age=0, must-revalidate".to_owned(),
        };
        let mut response = match fresh {
            true => Response::new(StatusCode::NOT_MODIFIED, Bytes::new()),
            false => Response::new(StatusCode::OK, file.bytes),
        };
        let headers = &mut response.headers;
        for (name, value) in [(ETAG, etag), (CACHE_CONTROL, caching)] {
            if let Ok(value) = HeaderValue::from_str(&value) {
                headers.insert(name, value);
            }
        }
        if fresh {
            return response;
        }
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
        headers.insert(ACCEPT_RANGES, HeaderValue::from_static("none"));
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        // An SVG opened by itself is a document that can hold script.
        if kind.starts_with("image/svg") {
            let inert = "default-src 'none'; style-src 'unsafe-inline'; sandbox";
            headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(inert));
        }
        response
    }

    /// The path of every published file, sorted.
    pub fn list(&self) -> Vec<String> {
        let mut found = Vec::new();
        let mut folder = |prefix: String, root: PathBuf| {
            for path in walk(&root) {
                if is_plain(&path) && content_type(&path).is_some() {
                    found.push(format!("{ASSET_PREFIX}/{prefix}/{path}"));
                }
            }
        };
        if let Some(public) = &self.public {
            folder("core".to_owned(), public.clone());
        }
        folder("template".to_owned(), self.templates.join("assets"));
        for theme in &self.themes {
            if let Some(root) = self.theme(theme) {
                folder(format!("template/{theme}"), root);
            }
        }
        for (module, files) in &self.modules {
            for path in files.keys() {
                if is_plain(path) && content_type(path).is_some() {
                    found.push(format!("{ASSET_PREFIX}/module/{module}/{path}"));
                }
            }
        }
        found.sort();
        found
    }
}

// Files below `root` with `/` between the parts. Links to folders are not
// followed, so a loop cannot trap it.
fn walk(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![(root.to_owned(), String::new())];
    while let Some((folder, prefix)) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => folders.push((entry.path(), format!("{name}/"))),
                Ok(_) if entry.path().is_file() => found.push(name),
                _ => {}
            }
        }
    }
    found
}

fn refusal(status: StatusCode, message: &'static str) -> Response {
    Response::text(message)
        .with_status(status)
        .with_header(CACHE_CONTROL, HeaderValue::from_static("no-store"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("lynx-assets-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        root
    }

    fn assets(root: &Path, settings: &[(&str, serde_json::Value)]) -> Assets {
        let mut config = Config::default();
        for (key, value) in settings {
            config.set(key, value.clone());
        }
        let modules = vec![("Notes", vec![("css/notes.css", b"n{}".as_slice())])];
        Assets::new(&config, Some(root.join("public")), root.join("templates"), modules).unwrap()
    }

    fn get(assets: &Assets, url: &str) -> Response {
        assets.serve(&Request::new(Method::GET, url).unwrap())
    }

    #[test]
    fn only_plain_names_of_listed_types_inside_the_folder_are_served() {
        let root = folder(
            "names",
            &[
                ("public/app.css", "a{}"),
                ("public/page.html", "<script>"),
                ("public/code.php", "<?php"),
                ("public/.env.txt", "KEY"),
                ("secret.txt", "outside"),
                ("templates/layout.html", "x"),
            ],
        );
        let assets = assets(&root, &[]);

        assert_eq!(get(&assets, "/assets/core/app.css").body.as_ref(), b"a{}");
        for url in [
            "/assets",
            "/assets/",
            "/assets/core",
            "/assets/core/",
            "/assets/other/app.css",
            "/assets/core/page.html",
            "/assets/core/code.php",
            "/assets/core/.env.txt",
            "/assets/core/missing.css",
            "/assets/core/../secret.txt",
            "/assets/core/%2e%2e/secret.txt",
            "/assets/core/..%2fsecret.txt",
            "/assets/core/..%5csecret.txt",
            "/assets/core//app.css",
            "/assets/core/./app.css",
            "/assets/core/app.css/",
            "/assets/core/app.css%00",
            "/assets/core/app.css::$DATA",
            "/assets/template/../layout.html",
            "/assets/module/Notes/../Notes/css/notes.css",
            "/assets/module/notes/css/notes.css",
            "/assets/module/Missing/css/notes.css",
        ] {
            let response = get(&assets, url);
            assert_eq!(response.status, StatusCode::NOT_FOUND, "{url}");
            assert_eq!(response.headers[CACHE_CONTROL], "no-store", "{url}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_folder_is_refused() {
        let root = folder("links", &[("public/app.css", "a{}"), ("secret.txt", "outside")]);
        std::os::unix::fs::symlink(root.join("secret.txt"), root.join("public/leak.txt")).unwrap();
        std::os::unix::fs::symlink(&root, root.join("public/up")).unwrap();
        std::os::unix::fs::symlink(root.join("public/app.css"), root.join("public/same.css")).unwrap();
        let assets = assets(&root, &[]);

        assert_eq!(get(&assets, "/assets/core/leak.txt").status, StatusCode::NOT_FOUND);
        assert_eq!(get(&assets, "/assets/core/up/secret.txt").status, StatusCode::NOT_FOUND);
        assert_eq!(get(&assets, "/assets/core/same.css").status, StatusCode::OK);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_url_carries_the_version_of_the_contents_it_names() {
        let root = folder("versions", &[("public/app.css", "a{}")]);
        let assets = assets(&root, &[]);

        let first = assets.url("app.css").unwrap();
        assert!(first.starts_with("/assets/core/app.css?v="), "{first}");
        let response = get(&assets, &first);
        assert_eq!(response.headers[CACHE_CONTROL], "public, max-age=31536000, immutable");
        assert_eq!(response.headers[CONTENT_TYPE], "text/css; charset=UTF-8");
        let plain = get(&assets, "/assets/core/app.css");
        assert_eq!(plain.headers[CACHE_CONTROL], "public, max-age=0, must-revalidate");

        let mut again = Request::new(Method::GET, "/assets/core/app.css").unwrap();
        let etags = format!("\"other\", W/{}", plain.headers[ETAG].to_str().unwrap());
        again.headers.insert(IF_NONE_MATCH, etags.parse().unwrap());
        let unchanged = assets.serve(&again);
        assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
        assert!(unchanged.body.is_empty());

        std::fs::write(root.join("public/app.css"), "a{color:red}").unwrap();
        assert_ne!(assets.url("app.css").unwrap(), first);
        let changed = assets.serve(&again);
        assert_eq!(changed.status, StatusCode::OK);
        assert_eq!(changed.body.as_ref(), b"a{color:red}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn themes_and_modules_have_their_own_names() {
        let root = folder(
            "themes",
            &[
                ("templates/assets/site.css", "site"),
                ("templates/assets/admin/only.css", "folder of the site"),
                ("templates/admin/assets/site.css", "admin"),
                ("templates/admin/dark/assets/site.css", "dark"),
                ("templates/hidden/assets/site.css", "hidden"),
            ],
        );
        let themed = assets(
            &root,
            &[("templates.themes", serde_json::json!(["admin", "admin/dark"]))],
        );
        let body = |url: &str| get(&themed, url).body;

        assert_eq!(body("/assets/template/site.css").as_ref(), b"site");
        assert_eq!(body("/assets/template/admin/site.css").as_ref(), b"admin");
        assert_eq!(body("/assets/template/admin/dark/site.css").as_ref(), b"dark");
        assert_eq!(
            get(&themed, "/assets/template/hidden/site.css").status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&themed, "/assets/template/admin/only.css").status,
            StatusCode::NOT_FOUND
        );
        let url = themed.template_url(Some("admin/dark"), "site.css").unwrap();
        assert!(url.starts_with("/assets/template/admin/dark/site.css?v="), "{url}");
        let url = themed.url("@Notes/css/notes.css").unwrap();
        assert!(url.starts_with("/assets/module/Notes/css/notes.css?v="), "{url}");
        assert_eq!(body(&url).as_ref(), b"n{}");
        assert_eq!(
            themed.list(),
            [
                "/assets/module/Notes/css/notes.css",
                "/assets/template/admin/dark/site.css",
                "/assets/template/admin/only.css",
                "/assets/template/admin/site.css",
                "/assets/template/site.css",
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_manifest_names_the_built_file() {
        let manifest = r#"{"app.js": "app.1a2b.js", "app.css": {"path": "app.3c4d.css"}}"#;
        let root = folder(
            "manifest",
            &[
                ("public/manifest.json", manifest),
                ("public/app.1a2b.js", "1"),
                ("public/app.3c4d.css", "a{}"),
            ],
        );
        let built = assets(&root, &[("assets.url", "https://cdn.example/".into())]);

        assert_eq!(
            built.url("app.js").unwrap(),
            "https://cdn.example/assets/core/app.1a2b.js"
        );
        assert_eq!(
            built.url("app.css").unwrap(),
            "https://cdn.example/assets/core/app.3c4d.css"
        );
        let response = get(&built, "/assets/core/app.1a2b.js");
        assert_eq!(response.headers[CACHE_CONTROL], "public, max-age=31536000, immutable");

        std::fs::write(root.join("public/manifest.json"), "[").unwrap();
        assert!(built.url("app.js").is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_file_is_loud_only_outside_production() {
        let root = folder("missing", &[("public/big.txt", "0123456789")]);

        let production = assets(&root, &[]);
        assert_eq!(production.url("no such.css").unwrap(), "/assets/core/no%20such.css");
        assert_eq!(production.url("@Gone/a.css").unwrap(), "/assets/module/Gone/a.css");
        let development = assets(&root, &[("app.env", "development".into())]);
        assert!(development.url("missing.css").is_err());
        assert!(development.template_url(Some("unlisted"), "a.css").is_err());

        let small = assets(&root, &[("assets.max_bytes", 9.into())]);
        assert_eq!(get(&small, "/assets/core/big.txt").status, StatusCode::NOT_FOUND);
        assert_eq!(get(&production, "/assets/core/big.txt").status, StatusCode::OK);
        std::fs::remove_dir_all(root).unwrap();
    }
}
