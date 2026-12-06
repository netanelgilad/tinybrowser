use std::collections::HashMap;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::BodyExt;
use net::{NetError, TransportError, WireRequest, WireResponse};
use url::Url;

use crate::sidecar::Sidecar;
use crate::template::{self, Context};
use crate::wrapper::Wrapper;

pub const BASE: &str = "http://web-platform.test:8000/";

pub const HTTPS_BASE: &str = "https://web-platform.test:8443/";

pub const H2_BASE: &str = "https://web-platform.test:9000/";

#[must_use]
pub fn base_for(relative: &str) -> &'static str {
    let (path, query) = relative.split_once('?').unwrap_or((relative, ""));
    let name = path.rsplit('/').next().unwrap_or(path);
    let mut flags: Vec<String> = Vec::new();
    let mut segments = name.split('.');
    let _ = segments.next();
    let mut tail: Vec<&str> = segments.collect();
    let _ = tail.pop();
    flags.extend(tail.into_iter().map(str::to_owned));
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if key == "wpt_flags" {
            flags.extend(value.split('|').map(str::to_owned));
        }
    }
    if flags.iter().any(|flag| flag == "h2") {
        H2_BASE
    } else if flags.iter().any(|flag| {
        matches!(
            flag.as_str(),
            "https" | "serviceworker" | "serviceworker-module"
        )
    }) {
        HTTPS_BASE
    } else {
        BASE
    }
}

const REPORT: &str = r#"
(function () {
  var reported = new WeakMap();
  var completed = new WeakSet();
  function isReportedTest(test) {
    return test !== null && typeof test === 'object' &&
        'index' in test && 'status' in test;
  }
  addEventListener('message', function (event) {
    var source = event.source;
    var data = event.data;
    if (!source || !data || typeof data !== 'object') {
      return;
    }
    if (data.type === 'result' && isReportedTest(data.test)) {
      var seen = reported.get(source);
      if (!seen) {
        seen = new Set();
        reported.set(source, seen);
      }
      if (seen.has(data.test.name)) {
        event.stopImmediatePropagation();
        return;
      }
      seen.add(data.test.name);
    } else if (data.type === 'complete' && Array.isArray(data.tests) &&
               data.status && typeof data.status === 'object') {
      if (completed.has(source)) {
        event.stopImmediatePropagation();
        return;
      }
      completed.add(source);
    }
  }, true);
  add_completion_callback(function (tests, harness_status) {
    window.__tinybrowser_result = JSON.stringify({
      status: harness_status.status,
      message: harness_status.message,
      stack: harness_status.stack,
      tests: tests.map(function (test) {
        return {
          name: test.name,
          status: test.status,
          message: test.message,
          stack: test.stack
        };
      })
    });
  });
  setup({output: 0, timeout_multiplier: 1, explicit_timeout: false, debug: false,
         message_events: ["completion"]});
})();
"#;

const TESTDRIVER_VENDOR: &str = r"
(function () {
  const internal = window.test_driver_internal = window.test_driver_internal || {};
  const pairs = () => String(document.cookie || '')
    .split('; ')
    .filter(pair => pair.length !== 0);
  internal.get_all_cookies = async function (_context) {
    return pairs().map(pair => {
      const equals = pair.indexOf('=');
      return {
        name: equals < 0 ? pair : pair.slice(0, equals),
        value: equals < 0 ? '' : pair.slice(equals + 1),
      };
    });
  };
  internal.delete_all_cookies = async function (_context) {
    for (const pair of pairs()) {
      const equals = pair.indexOf('=');
      const name = equals < 0 ? pair : pair.slice(0, equals);
      document.cookie = name + '=; expires=Thu, 01 Jan 1970 00:00:00 GMT; path=/';
    }
  };
})();
";

#[derive(Debug)]
enum Unserved {
    Handler,
    Missing,
}

pub(crate) struct Headers {
    pub(crate) content_type: Option<String>,
    pub(crate) list: Vec<(String, String)>,
}

pub(crate) struct RequestContext<'a> {
    pub(crate) url: &'a Url,
    pub(crate) headers: &'a [(String, String)],
}

struct Served {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

pub(crate) struct Origin {
    root: PathBuf,
    content_types: HashMap<String, String>,
}

impl Origin {
    pub(crate) fn new(root: PathBuf, content_types: HashMap<String, String>) -> Self {
        Self {
            root,
            content_types,
        }
    }

    fn content_type_for(&self, file: &Path) -> String {
        file.extension()
            .and_then(|extension| extension.to_str())
            .and_then(|extension| self.content_types.get(extension))
            .cloned()
            .unwrap_or_else(|| "application/octet-stream".to_owned())
    }

    fn headers_for(file: &Path, request: &RequestContext<'_>) -> Headers {
        let mut list = Vec::new();
        if let Some(directory) = file.parent() {
            Self::load_headers(&directory.join("__dir__"), request, &mut list);
        }
        Self::load_headers(file, request, &mut list);
        let content_type = list
            .iter()
            .rev()
            .find(|(name, _)| name == "content-type")
            .map(|(_, value)| value.clone());
        list.retain(|(name, _)| name != "content-type");
        Headers { content_type, list }
    }

    fn load_headers(base: &Path, request: &RequestContext<'_>, list: &mut Vec<(String, String)>) {
        let sub = path_with_suffix(base, ".sub.headers");
        let plain = path_with_suffix(base, ".headers");
        let (path, expand) = if sub.is_file() {
            (sub, true)
        } else if plain.is_file() {
            (plain, false)
        } else {
            return;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let text = if expand {
            let context = Context {
                url: request.url,
                headers: request.headers,
            };
            match template::substitute(&String::from_utf8_lossy(&bytes), &context) {
                Ok(text) => text,
                Err(error) => {
                    eprintln!("wpt-harness: {}: {error}", path.display());
                    return;
                }
            }
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            set_header(list, name.trim(), value.trim());
        }
    }

    fn respond(&self, url: &Url, request_headers: &[(String, String)]) -> Result<Served, Unserved> {
        let path = percent_encoding::percent_decode_str(url.path())
            .decode_utf8()
            .map_err(|_| Unserved::Missing)?;
        if path == "/resources/testharnessreport.js" {
            return Ok(Served {
                status: 200,
                headers: vec![("content-type".to_owned(), "text/javascript".to_owned())],
                body: REPORT.as_bytes().to_vec(),
            });
        }
        if path == "/resources/testdriver-vendor.js" {
            return Ok(Served {
                status: 200,
                headers: vec![("content-type".to_owned(), "text/javascript".to_owned())],
                body: TESTDRIVER_VENDOR.as_bytes().to_vec(),
            });
        }
        let relative = Path::new(path.trim_start_matches('/'));
        if relative
            .components()
            .any(|component| component == Component::ParentDir)
        {
            return Err(Unserved::Missing);
        }
        if relative
            .extension()
            .is_some_and(|extension| extension == "py")
        {
            return Err(Unserved::Handler);
        }
        let context = RequestContext {
            url,
            headers: request_headers,
        };
        let pipes = Pipes::from_url(url);
        if let Some((wrapper, source)) = Wrapper::for_url(&path) {
            let file = self.root.join(&source);
            let Ok(body) = std::fs::read(&file) else {
                return Err(Unserved::Missing);
            };
            let mut headers = Self::headers_for(&file, &context);
            pipes.apply(&mut headers.list);
            let js_url = &url.path()[..url.path().len() - ".html".len()];
            let html = wrapper.render(&body, &format!("{js_url}.js"));
            let content_type = headers
                .content_type
                .unwrap_or_else(|| "text/html".to_owned());
            return Ok(Served {
                status: 200,
                headers: with_content_type(headers.list, content_type),
                body: html.into_bytes(),
            });
        }
        let file = self.root.join(relative);
        let Ok(body) = std::fs::read(&file) else {
            return Err(Unserved::Missing);
        };
        let mut headers = Self::headers_for(&file, &context);
        let content_type = headers
            .content_type
            .clone()
            .unwrap_or_else(|| self.content_type_for(&file));
        let sub_pipe = pipes.apply(&mut headers.list);
        let substitute = sub_pipe || path.contains(".sub.");
        let body = if substitute {
            let text = String::from_utf8_lossy(&body);
            let template_context = Context {
                url: context.url,
                headers: context.headers,
            };
            match template::substitute_escaped(
                &text,
                &template_context,
                template::Escape::for_path(&path),
            ) {
                Ok(expanded) => expanded.into_bytes(),
                Err(error) => {
                    eprintln!("wpt-harness: {path}: {error}");
                    return Ok(Served {
                        status: 500,
                        headers: with_content_type(headers.list, content_type),
                        body: error.into_bytes(),
                    });
                }
            }
        } else {
            body
        };
        Ok(Served {
            status: 200,
            headers: with_content_type(headers.list, content_type),
            body,
        })
    }
}

struct Pipes {
    headers: Vec<(String, String)>,
    substitute: bool,
}

impl Pipes {
    fn from_url(url: &Url) -> Self {
        let mut pipes = Self {
            headers: Vec::new(),
            substitute: false,
        };
        for (key, value) in url.query_pairs() {
            if key != "pipe" {
                continue;
            }
            for pipe in value.split('|') {
                if pipe == "sub" {
                    pipes.substitute = true;
                } else if let Some(arguments) = pipe
                    .strip_prefix("header(")
                    .and_then(|rest| rest.strip_suffix(')'))
                    && let Some((name, value)) = arguments.split_once(',')
                {
                    pipes
                        .headers
                        .push((name.trim().to_owned(), value.trim().to_owned()));
                }
            }
        }
        pipes
    }

    fn apply(&self, list: &mut Vec<(String, String)>) -> bool {
        list.extend(self.headers.iter().cloned());
        self.substitute
    }
}

fn with_content_type(
    mut list: Vec<(String, String)>,
    content_type: String,
) -> Vec<(String, String)> {
    list.push(("content-type".to_owned(), content_type));
    list
}

fn connect(reason: &str) -> NetError {
    NetError::Transport(TransportError::Connect(reason.into()))
}

pub(crate) struct FrameTransport {
    origin: Arc<Origin>,
    sidecar: Option<Sidecar>,
}

impl FrameTransport {
    pub(crate) fn new(origin: Arc<Origin>, sidecar: Option<Sidecar>) -> Self {
        Self { origin, sidecar }
    }
}

impl net::Transport for FrameTransport {
    fn exchange(
        &self,
        request: WireRequest,
        _budget: net::HopBudget,
    ) -> Pin<Box<dyn Future<Output = Result<WireResponse, NetError>> + Send + '_>> {
        Box::pin(async move {
            let headers: Vec<(String, String)> = request
                .headers
                .iter()
                .map(|(name, value)| (name.to_owned(), net::isomorphic_decode(value)))
                .collect();
            let served = match self.origin.respond(&request.url, &headers) {
                Ok(served) => served,
                Err(Unserved::Handler | Unserved::Missing) => {
                    let Some(sidecar) = self.sidecar else {
                        return Err(connect("wptserve is not running"));
                    };
                    let served = sidecar.exchange(request).await?;
                    let body = http_body_util::Full::new(served.body)
                        .map_err(|infallible| match infallible {})
                        .boxed_unsync();
                    return Ok(WireResponse {
                        status: served.status,
                        headers: served.headers,
                        body,
                        http2: false,
                    });
                }
            };
            let mut mapped = net::HeaderMap::new();
            for (name, value) in served.headers {
                mapped
                    .insert(&name, value)
                    .map_err(|_| connect("invalid response header"))?;
            }
            let body = http_body_util::Full::new(Bytes::from(served.body))
                .map_err(|infallible| match infallible {})
                .boxed_unsync();
            Ok(WireResponse {
                status: served.status,
                headers: mapped,
                body,
                http2: false,
            })
        })
    }
}

fn path_with_suffix(base: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", base.display()))
}

fn set_header(list: &mut Vec<(String, String)>, name: &str, value: &str) {
    let name = name.to_ascii_lowercase();
    if let Some(entry) = list.iter_mut().find(|(existing, _)| *existing == name) {
        value.clone_into(&mut entry.1);
    } else {
        list.push((name, value.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::{Origin, RequestContext};

    fn root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "wpt-harness-services-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dir")).expect("root created");
        root
    }

    fn origin(name: &str) -> Origin {
        Origin::new(
            root(name),
            HashMap::from([("html".to_owned(), "text/html".to_owned())]),
        )
    }

    fn headers(origin: &Origin, url: &str) -> super::Headers {
        let url = url::Url::parse(url).expect("URL");
        Origin::headers_for(
            &origin.root.join("dir/data.txt"),
            &RequestContext {
                url: &url,
                headers: &[],
            },
        )
    }

    fn url(path: &str) -> url::Url {
        url::Url::parse(&format!("http://web-platform.test:8000{path}")).expect("test URL")
    }

    #[test]
    fn a_static_file_is_served_and_a_handler_is_not() {
        let origin = origin("handler");
        let root = origin.root.clone();
        std::fs::write(root.join("dir/data.txt"), b"from a file").expect("file written");
        std::fs::write(
            root.join("dir/handler.py"),
            b"def main(request, response): ...",
        )
        .expect("handler written");

        let served = origin
            .respond(&url("/dir/data.txt"), &[])
            .expect("static file");
        assert_eq!(served.body, b"from a file");
        assert!(
            origin.respond(&url("/dir/handler.py"), &[]).is_err(),
            "a wptserve handler is forwarded, not its own source"
        );
        assert!(
            origin.respond(&url("/dir/missing.txt"), &[]).is_err(),
            "an absent file is not served"
        );
        std::fs::remove_dir_all(&root).expect("root removed");
    }

    #[test]
    fn content_types_and_header_files_follow_wptserve() {
        let origin = origin("headers");
        let root = origin.root.clone();
        std::fs::write(root.join("dir/data.txt"), b"x").expect("file");
        std::fs::write(
            root.join("dir/__dir__.headers"),
            "X-Content-Type-Options: nosniff\n",
        )
        .expect("dir headers");
        std::fs::write(root.join("dir/data.txt.headers"), "X-Plain: yes\n").expect("headers");
        std::fs::write(
            root.join("dir/data.txt.sub.headers"),
            "Access-Control-Allow-Origin: {{location[server]}}\n",
        )
        .expect("sub headers");
        let headers = headers(&origin, "http://web-platform.test:8000/dir/data.txt");
        assert_eq!(
            headers.list,
            vec![
                ("x-content-type-options".to_owned(), "nosniff".to_owned()),
                (
                    "access-control-allow-origin".to_owned(),
                    "http://web-platform.test:8000".to_owned()
                ),
            ],
            "the .sub.headers sibling replaces the plain one"
        );
        assert_eq!(headers.content_type, None);
        assert_eq!(
            origin.content_type_for(std::path::Path::new("a.txt")),
            "application/octet-stream",
            "only extensions the passed table names are known"
        );
        std::fs::remove_dir_all(&root).expect("root removed");
    }

    #[test]
    fn a_sub_body_is_expanded_with_wptserve_escaping() {
        let origin = origin("sub-body");
        let root = origin.root.clone();
        std::fs::write(
            root.join("dir/t.sub.html"),
            b"<p>{{host}}</p><p>{{GET[q]}}</p>",
        )
        .expect("template body");
        std::fs::write(root.join("dir/plain.txt"), b"{{host}}").expect("plain body");
        std::fs::write(root.join("dir/raw.sub.txt"), b"{{GET[q]}}").expect("raw template");

        let served = origin
            .respond(&url("/dir/t.sub.html?q=a%26b%3Cc"), &[])
            .expect("template");
        assert_eq!(
            String::from_utf8(served.body).expect("UTF-8"),
            "<p>web-platform.test</p><p>a&amp;b&lt;c</p>",
            "markup escapes each substituted value"
        );

        let served = origin
            .respond(&url("/dir/raw.sub.txt?q=a%26b"), &[])
            .expect("raw template");
        assert_eq!(
            String::from_utf8(served.body).expect("UTF-8"),
            "a&b",
            "a non-markup pipe does not escape"
        );

        let served = origin
            .respond(&url("/dir/plain.txt"), &[])
            .expect("plain body");
        assert_eq!(
            String::from_utf8(served.body).expect("UTF-8"),
            "{{host}}",
            "a file without .sub. is not a template"
        );
        std::fs::remove_dir_all(&root).expect("root removed");
    }

    #[test]
    fn a_test_filename_flag_selects_its_origin() {
        use super::{BASE, H2_BASE, HTTPS_BASE, base_for};

        assert_eq!(base_for("dom/nodes/plain.html"), BASE);
        assert_eq!(base_for("dom/nodes/thing.https.html"), HTTPS_BASE);
        assert_eq!(base_for("dom/nodes/thing.https.any.html?1-10"), HTTPS_BASE);
        assert_eq!(base_for("dom/nodes/thing.h2.html"), H2_BASE);
        assert_eq!(base_for("websockets/thing.any.html?wpt_flags=h2"), H2_BASE);
        assert_eq!(
            base_for("dom/nodes/thing.any.html?wpt_flags=https"),
            HTTPS_BASE
        );
    }

    #[test]
    fn an_any_wrapper_is_served_from_its_script() {
        let origin = origin("wrapper");
        let root = origin.root.clone();
        std::fs::write(
            root.join("dir/multi.any.js"),
            "// META: global=window\ntest(() => {}, 'x');\n",
        )
        .expect("source");
        let served = origin
            .respond(&url("/dir/multi.any.html"), &[])
            .expect("wrapper");
        let html = String::from_utf8(served.body).expect("HTML");
        assert!(html.contains("self.GLOBAL"));
        assert!(html.contains("<script src=\"/dir/multi.any.js\"></script>"));
        std::fs::remove_dir_all(&root).expect("root removed");
    }
}
