//! The backoffice's front end, served by the backoffice itself (`--backoffice-ui`): the
//! directory `pnpm build` writes in `backoffice-ui/` (its `dist/`), at `/` beside the API
//! under `/api`. Page and API are then one origin, so nothing needs listing for CORS, and
//! the page is served with the API's own HTTPS.
//!
//! The point is who hands the browser the page. The page holds the operator's Google token
//! and acts with it, so whoever serves it can act as the operator. Behind a reverse proxy
//! that serves `dist/` itself, that is the proxy's host; served from here, it is only this
//! process. Inside an enclave (`enclave/`), where the host carries every connection and must
//! not be able to act for anyone, that is the difference that matters: the page is part of
//! the image, as the API is.
//!
//! Every file is read once, at start, and served from memory, so what is served is what was
//! there then; a new build needs a restart. Only the files read are served, each at its own
//! path, and `/` is `index.html`: the page routes on the URL's fragment, which never reaches
//! a server. A request for anything else is a 404. Its pages need no sign-in (a page has to
//! load before it can ask for one); the API under them still does, and every request still
//! has to be addressed to a name the backoffice answers to (`backoffice::guard`).

use std::{collections::BTreeMap, path::Path};

use axum::{
    body::Bytes,
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use eyre::{Result, WrapErr, ensure};

/// Most files a front end may have: a build writes a handful.
const MAX_FILES: usize = 256;
/// Most bytes all of them may hold together, since they are kept in memory for the run. A
/// build is a few hundred kilobytes.
const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// A built front end, read.
pub(crate) struct Ui {
    /// By path relative to the directory, `/`-separated, with no leading `/`.
    files: BTreeMap<String, File>,
    /// Where it was read from, for the startup line.
    dir: std::path::PathBuf,
}

struct File {
    content_type: &'static str,
    bytes: Bytes,
}

impl Ui {
    /// Reads every file under `dir`. Refused: a directory with no `index.html` (not a build,
    /// or the source rather than its `dist/`), a symbolic link (what is served is what is in
    /// the directory, nothing it points elsewhere to), and more files or bytes than a front
    /// end has.
    pub(crate) fn load(dir: &Path) -> Result<Self> {
        let mut files = BTreeMap::new();
        let mut total = 0;
        read_dir(dir, "", &mut files, &mut total)
            .wrap_err_with(|| format!("--backoffice-ui {}", dir.display()))?;
        ensure!(
            files.contains_key("index.html"),
            "--backoffice-ui {}: no index.html there. Point it at the directory `pnpm build` \
             writes in backoffice-ui (dist/), not at the source",
            dir.display()
        );
        Ok(Self {
            files,
            dir: dir.to_owned(),
        })
    }

    /// Where it was read from, and how much, for the startup line.
    pub(crate) fn describe(&self) -> String {
        format!(
            "its page from {} ({} files)",
            self.dir.display(),
            self.files.len()
        )
    }

    /// The answer to a `GET` or `HEAD` of `path`, a request's path as it came: the file
    /// there, `index.html` for `/`, and a 404 for anything else.
    pub(crate) fn answer(&self, method: &Method, path: &str) -> Response {
        let name = match path.strip_prefix('/') {
            Some("") => "index.html",
            Some(name) => name,
            None => "",
        };
        let Some(file) = self.files.get(name) else {
            return (
                StatusCode::NOT_FOUND,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "not found\n",
            )
                .into_response();
        };
        let body = if method == Method::HEAD {
            Bytes::new()
        } else {
            file.bytes.clone()
        };
        let mut response = (
            [
                (header::CONTENT_TYPE, file.content_type),
                // Read again on every load: a restart with a new build is seen at once.
                (header::CACHE_CONTROL, "no-cache"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                // Never inside another site's frame, where a click meant for that site can be
                // made to land on one of the page's buttons. Only a header can say this; the
                // page's own `<meta>` policy cannot (backoffice-ui/README.md).
                (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
                (header::X_FRAME_OPTIONS, "DENY"),
            ],
            body,
        )
            .into_response();
        if method == Method::HEAD {
            response
                .headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(file.bytes.len()));
        }
        response
    }
}

/// Whether `path` is the API's, which the front end never answers for, whether or not it
/// is served: `/api` and everything under it.
pub(crate) fn is_api(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

fn read_dir(
    dir: &Path,
    prefix: &str,
    files: &mut BTreeMap<String, File>,
    total: &mut u64,
) -> Result<()> {
    let entries =
        std::fs::read_dir(dir).wrap_err_with(|| format!("could not read {}", dir.display()))?;
    for entry in entries {
        let entry = entry.wrap_err_with(|| format!("could not read {}", dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .wrap_err_with(|| format!("could not read {}", path.display()))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            eyre::bail!("{} is not named in UTF-8", path.display());
        };
        let relative = format!("{prefix}{name}");
        ensure!(
            !kind.is_symlink(),
            "{} is a symbolic link; serve a directory of plain files",
            path.display()
        );
        if kind.is_dir() {
            read_dir(&path, &format!("{relative}/"), files, total)?;
            continue;
        }
        ensure!(
            files.len() < MAX_FILES,
            "more than {MAX_FILES} files; a front end's build has a handful"
        );
        let bytes =
            std::fs::read(&path).wrap_err_with(|| format!("could not read {}", path.display()))?;
        *total += bytes.len() as u64;
        ensure!(
            *total <= MAX_BYTES,
            "more than {} MiB, all kept in memory; a front end's build is far less",
            MAX_BYTES / 1024 / 1024
        );
        files.insert(
            relative,
            File {
                content_type: content_type(&name),
                bytes: bytes.into(),
            },
        );
    }
    Ok(())
}

/// The `Content-Type` a file is served with, by its extension: what a Vite build writes,
/// and anything else as bytes, which a browser will not run (`nosniff`).
fn content_type(name: &str) -> &'static str {
    let extension = name.rsplit_once('.').map_or("", |(_, extension)| extension);
    match extension.to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(dir: &Path) {
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<!doctype html><title>b</title>").unwrap();
        std::fs::write(dir.join("config.json"), r#"{"api": ""}"#).unwrap();
        std::fs::write(dir.join("assets/index-abc.js"), "export {}").unwrap();
    }

    async fn body(response: Response) -> (StatusCode, String, String) {
        let status = response.status();
        let kind = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, kind, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// `/` is the page, each file is at its own path with its type, and nothing else is
    /// served: not a path outside the directory, not one spelled another way.
    #[tokio::test]
    async fn the_build_is_served_file_by_file_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        build(dir.path());
        let ui = Ui::load(dir.path()).unwrap();
        assert!(ui.describe().contains("3 files"), "{}", ui.describe());

        let (status, kind, text) = body(ui.answer(&Method::GET, "/")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(kind.starts_with("text/html"), "{kind}");
        assert!(text.contains("<title>b</title>"));
        let (_, kind, text) = body(ui.answer(&Method::GET, "/assets/index-abc.js")).await;
        assert!(kind.starts_with("text/javascript"), "{kind}");
        assert_eq!(text, "export {}");
        let (_, kind, _) = body(ui.answer(&Method::GET, "/config.json")).await;
        assert_eq!(kind, "application/json");

        let page = ui.answer(&Method::GET, "/index.html");
        for (name, value) in [
            ("content-security-policy", "frame-ancestors 'none'"),
            ("x-frame-options", "DENY"),
            ("x-content-type-options", "nosniff"),
        ] {
            assert_eq!(page.headers()[name], value, "{name}");
        }

        let (status, _, text) = body(ui.answer(&Method::HEAD, "/config.json")).await;
        assert_eq!((status, text.as_str()), (StatusCode::OK, ""));

        for missing in [
            "/missing.js",
            "/assets/",
            "/assets",
            "/../index.html",
            "/assets/../index.html",
            "/%69ndex.html",
            "//index.html",
            "",
        ] {
            let (status, _, _) = body(ui.answer(&Method::GET, missing)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{missing:?}");
        }
    }

    /// A directory that is not a build is refused at start, naming what is wrong.
    #[test]
    fn what_is_not_a_build_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        let err = format!("{:#}", Ui::load(dir.path()).err().unwrap());
        assert!(err.contains("no index.html"), "{err}");

        let err = format!("{:#}", Ui::load(&dir.path().join("dist")).err().unwrap());
        assert!(err.contains("could not read"), "{err}");

        #[cfg(unix)]
        {
            build(dir.path());
            std::os::unix::fs::symlink("/etc/hosts", dir.path().join("hosts")).unwrap();
            let err = format!("{:#}", Ui::load(dir.path()).err().unwrap());
            assert!(err.contains("symbolic link"), "{err}");
        }
    }

    #[test]
    fn the_api_is_api_and_nothing_else_is() {
        for path in ["/api", "/api/", "/api/pairs", "/api/auth"] {
            assert!(is_api(path), "{path}");
        }
        for path in ["/", "/apis", "/api.js", "/assets/api.js", "/index.html"] {
            assert!(!is_api(path), "{path}");
        }
    }
}
