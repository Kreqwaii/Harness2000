use std::collections::{BTreeMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::OnceLock;
use std::time::Duration;

use axum::{
    body::{to_bytes, Body},
    extract::{Path, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::remote::SESSION_COOKIE_NAME;
use crate::state::AppState;

/// Header attached to outbound proxy requests to block recursive self-proxying.
const PROXY_LOOP_HEADER: &str = "x-harness-browser-proxy";
/// Maximum request body forwarded through the localhost reverse proxy (20 MiB).
pub const MAX_PROXY_REQ_BODY_BYTES: usize = 20 * 1024 * 1024;
/// Maximum response body size eligible for text URL rewriting (8 MiB).
const MAX_REWRITE_RES_BODY_BYTES: usize = 8 * 1024 * 1024;
/// Connect timeout for local servers.
const PROXY_CONNECT_TIMEOUT_SECS: u64 = 5;
/// Total request timeout for local servers.
const PROXY_REQUEST_TIMEOUT_SECS: u64 = 60;
/// Base path prefix for all proxied localhost traffic.
const PROXY_BASE_PATH: &str = "/api/browser/proxy";

/// Active local TCP listener exposed to the Localhost Browser port picker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalPortInfo {
    pub port: u16,
    pub host: String,
    pub url: String,
    pub pid: u32,
    pub process_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProxyTarget {
    scheme: String,
    host: String,
    port: u16,
}

impl ProxyTarget {
    fn proxy_prefix(&self) -> String {
        format!(
            "{PROXY_BASE_PATH}/{}/{}/{}",
            self.scheme, self.host, self.port
        )
    }

    fn origin(&self) -> String {
        if (self.scheme == "http" && self.port == 80)
            || (self.scheme == "https" && self.port == 443)
        {
            format!("{}://{}", self.scheme, self.host)
        } else {
            format!("{}://{}:{}", self.scheme, self.host, self.port)
        }
    }

    fn host_header(&self) -> String {
        if (self.scheme == "http" && self.port == 80)
            || (self.scheme == "https" && self.port == 443)
        {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Alternative loopback origin (`localhost` <-> `127.0.0.1`) on the same scheme and port.
    fn alt_loopback_origin(&self) -> String {
        let alt_host = if self.host == "localhost" {
            "127.0.0.1"
        } else {
            "localhost"
        };
        if (self.scheme == "http" && self.port == 80)
            || (self.scheme == "https" && self.port == 443)
        {
            format!("{}://{}", self.scheme, alt_host)
        } else {
            format!("{}://{}:{}", self.scheme, alt_host, self.port)
        }
    }
}

fn proxy_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .danger_accept_invalid_certs(true)
            .no_proxy()
            .connect_timeout(Duration::from_secs(PROXY_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(PROXY_REQUEST_TIMEOUT_SECS))
            .build()
            .expect("Failed to build localhost proxy HTTP client")
    })
}

/// Lists active local TCP servers listening on loopback or wildcard addresses.
pub async fn list_local_ports(State(state): State<AppState>) -> Json<Vec<LocalPortInfo>> {
    let harness_port = state.server_port;
    let ports = tokio::task::spawn_blocking(move || discover_local_ports(harness_port))
        .await
        .unwrap_or_default();
    Json(ports)
}

/// Handles `/api/browser/proxy/:scheme/:host/:port` (without trailing slash).
/// Redirects `GET`/`HEAD` requests to the trailing-slash root so relative assets resolve inside the proxy prefix.
pub async fn proxy_localhost_no_slash(
    State(state): State<AppState>,
    Path((scheme, host, port)): Path<(String, String, u16)>,
    req: Request,
) -> Response {
    let target = match validate_proxy_target(&scheme, &host, port, state.server_port) {
        Ok(t) => t,
        Err((status, msg)) => return plain_error(status, &msg),
    };

    if req.method() == Method::GET || req.method() == Method::HEAD {
        let query_suffix = req
            .uri()
            .query()
            .map(|q| format!("?{q}"))
            .unwrap_or_default();
        let location = format!("{}/{query_suffix}", target.proxy_prefix());
        let mut headers = HeaderMap::new();
        if let Ok(val) = HeaderValue::from_str(&location) {
            headers.insert(header::LOCATION, val);
        }
        return (StatusCode::TEMPORARY_REDIRECT, headers, Body::empty()).into_response();
    }

    proxy_localhost_inner(state, target, req).await
}

/// Handles `/api/browser/proxy/:scheme/:host/:port/` (root with trailing slash).
pub async fn proxy_localhost_slash(
    State(state): State<AppState>,
    Path((scheme, host, port)): Path<(String, String, u16)>,
    req: Request,
) -> Response {
    let target = match validate_proxy_target(&scheme, &host, port, state.server_port) {
        Ok(t) => t,
        Err((status, msg)) => return plain_error(status, &msg),
    };
    proxy_localhost_inner(state, target, req).await
}

/// Handles `/api/browser/proxy/:scheme/:host/:port/*rest`.
pub async fn proxy_localhost_path(
    State(state): State<AppState>,
    Path((scheme, host, port, _rest)): Path<(String, String, u16, String)>,
    req: Request,
) -> Response {
    let target = match validate_proxy_target(&scheme, &host, port, state.server_port) {
        Ok(t) => t,
        Err((status, msg)) => return plain_error(status, &msg),
    };
    proxy_localhost_inner(state, target, req).await
}

fn validate_proxy_target(
    scheme: &str,
    host: &str,
    port: u16,
    harness_port: u16,
) -> Result<ProxyTarget, (StatusCode, String)> {
    let scheme_norm = scheme.to_ascii_lowercase();
    if scheme_norm != "http" && scheme_norm != "https" {
        return Err((
            StatusCode::BAD_REQUEST,
            "Only http and https schemes are supported".to_string(),
        ));
    }

    let host_norm = host.to_ascii_lowercase();
    if host_norm != "localhost" && host_norm != "127.0.0.1" {
        return Err((
            StatusCode::BAD_REQUEST,
            "Only localhost and 127.0.0.1 targets are allowed".to_string(),
        ));
    }

    if port == 0 {
        return Err((StatusCode::BAD_REQUEST, "Invalid port".to_string()));
    }

    if harness_port != 0 && port == harness_port {
        return Err((
            StatusCode::BAD_REQUEST,
            "Cannot proxy Harness2000's own port".to_string(),
        ));
    }

    Ok(ProxyTarget {
        scheme: scheme_norm,
        host: host_norm,
        port,
    })
}

async fn proxy_localhost_inner(_state: AppState, target: ProxyTarget, req: Request) -> Response {
    if req.headers().contains_key(PROXY_LOOP_HEADER) {
        return plain_error(
            StatusCode::LOOP_DETECTED,
            "Recursive browser proxy loop detected",
        );
    }

    let (parts, body) = req.into_parts();
    let wants_html = parts
        .headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/html"))
        .unwrap_or(false);

    let upstream_path = extract_upstream_raw_path(parts.uri.path());
    let query_suffix = parts
        .uri
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let upstream_url = format!(
        "{}://{}:{}{}{}",
        target.scheme, target.host, target.port, upstream_path, query_suffix
    );
    let proxy_prefix = target.proxy_prefix();

    let body_bytes = match to_bytes(body, MAX_PROXY_REQ_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return plain_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request body exceeds 20 MiB proxy limit",
            );
        }
    };

    let reqwest_method = match reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) {
        Ok(m) => m,
        Err(_) => return plain_error(StatusCode::METHOD_NOT_ALLOWED, "Unsupported HTTP method"),
    };

    let mut out_headers = reqwest::header::HeaderMap::new();
    for (name, value) in &parts.headers {
        let lower = name.as_str().to_ascii_lowercase();
        if is_hop_by_hop(&lower)
            || lower == "host"
            || lower == "content-length"
            || lower == "accept-encoding"
            || lower == PROXY_LOOP_HEADER
        {
            continue;
        }
        if lower == "cookie" {
            if let Ok(raw_cookie) = value.to_str() {
                if let Some(filtered) = strip_tunnel_session_cookie(raw_cookie) {
                    if let Ok(val) = reqwest::header::HeaderValue::from_str(&filtered) {
                        out_headers.append(reqwest::header::COOKIE, val);
                    }
                }
            }
            continue;
        }
        if lower == "origin" || lower == "referer" {
            if let Ok(raw_val) = value.to_str() {
                if let Some(rewritten) =
                    rewrite_request_origin_or_referer(raw_val, &proxy_prefix, &target, lower == "origin")
                {
                    if let (Ok(hname), Ok(hval)) = (
                        reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()),
                        reqwest::header::HeaderValue::from_str(&rewritten),
                    ) {
                        out_headers.append(hname, hval);
                    }
                }
            }
            continue;
        }
        if let (Ok(hname), Ok(hval)) = (
            reqwest::header::HeaderName::from_bytes(name.as_str().as_bytes()),
            reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            out_headers.append(hname, hval);
        }
    }

    if let Ok(host_val) = reqwest::header::HeaderValue::from_str(&target.host_header()) {
        out_headers.insert(reqwest::header::HOST, host_val);
    }
    out_headers.insert(
        reqwest::header::ACCEPT_ENCODING,
        reqwest::header::HeaderValue::from_static("identity"),
    );
    out_headers.insert(
        reqwest::header::HeaderName::from_static(PROXY_LOOP_HEADER),
        reqwest::header::HeaderValue::from_static("1"),
    );

    let mut request_builder = proxy_http_client()
        .request(reqwest_method, &upstream_url)
        .headers(out_headers);
    if !body_bytes.is_empty() {
        request_builder = request_builder.body(body_bytes);
    }

    let upstream_res = match request_builder.send().await {
        Ok(res) => res,
        Err(err) => {
            tracing::debug!(url = %upstream_url, error = %err, "[BrowserProxy] Upstream error");
            return upstream_unreachable_response(&target, &err.to_string(), wants_html);
        }
    };

    let status = StatusCode::from_u16(upstream_res.status().as_u16())
        .unwrap_or(StatusCode::BAD_GATEWAY);

    let content_type = upstream_res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let content_encoding = upstream_res
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let content_length_hint = upstream_res.content_length();

    let mut response_headers = HeaderMap::new();
    for (name, value) in upstream_res.headers() {
        let lower = name.as_str().to_ascii_lowercase();
        if is_hop_by_hop(&lower)
            || lower == "x-frame-options"
            || lower == "content-security-policy"
            || lower == "content-security-policy-report-only"
            || lower == "content-length"
        {
            continue;
        }
        if lower == "location" {
            if let Ok(raw_loc) = value.to_str() {
                let rewritten = rewrite_location_header(raw_loc, &proxy_prefix, &target);
                if let Ok(val) = HeaderValue::from_str(&rewritten) {
                    response_headers.insert(header::LOCATION, val);
                }
            }
            continue;
        }
        if lower == "set-cookie" {
            if let Ok(raw_cookie) = value.to_str() {
                let rewritten = rewrite_set_cookie_header(raw_cookie, &proxy_prefix);
                if let Ok(val) = HeaderValue::from_str(&rewritten) {
                    response_headers.append(header::SET_COOKIE, val);
                }
            }
            continue;
        }
        if let (Ok(hname), Ok(hval)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            response_headers.append(hname, hval);
        }
    }

    let rewrite_kind = classify_rewrite_kind(&content_type, &content_encoding);
    let can_buffer_for_rewrite = rewrite_kind != RewriteKind::None
        && content_length_hint.is_none_or(|len| len <= MAX_REWRITE_RES_BODY_BYTES as u64);

    if can_buffer_for_rewrite {
        match upstream_res.bytes().await {
            Ok(raw_bytes) => {
                if raw_bytes.len() <= MAX_REWRITE_RES_BODY_BYTES {
                    if let Ok(text) = std::str::from_utf8(&raw_bytes) {
                        let rewritten = match rewrite_kind {
                            RewriteKind::Html => {
                                rewrite_proxied_html(text, &proxy_prefix, &target)
                            }
                            RewriteKind::Css => rewrite_proxied_css(text, &proxy_prefix, &target),
                            RewriteKind::Js => rewrite_proxied_js(text, &proxy_prefix),
                            RewriteKind::None => unreachable!(),
                        };
                        return (status, response_headers, Body::from(rewritten)).into_response();
                    }
                }
                return (status, response_headers, Body::from(raw_bytes)).into_response();
            }
            Err(err) => {
                return upstream_unreachable_response(&target, &err.to_string(), wants_html);
            }
        }
    }

    // Stream binary, compressed, or large responses directly without buffering in RAM.
    let stream = upstream_res.bytes_stream();
    (status, response_headers, Body::from_stream(stream)).into_response()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RewriteKind {
    None,
    Html,
    Css,
    Js,
}

fn classify_rewrite_kind(content_type: &str, content_encoding: &str) -> RewriteKind {
    if !content_encoding.is_empty() && content_encoding != "identity" {
        return RewriteKind::None;
    }
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    match mime {
        "text/html" | "application/xhtml+xml" => RewriteKind::Html,
        "text/css" => RewriteKind::Css,
        "text/javascript"
        | "application/javascript"
        | "application/x-javascript"
        | "text/ecmascript"
        | "application/ecmascript" => RewriteKind::Js,
        _ => RewriteKind::None,
    }
}

fn is_hop_by_hop(name_lower: &str) -> bool {
    matches!(
        name_lower,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Extracts the raw percent-encoded path after `/api/browser/proxy/{scheme}/{host}/{port}`.
fn extract_upstream_raw_path(full_path: &str) -> &str {
    let mut slash_count = 0usize;
    for (idx, b) in full_path.bytes().enumerate() {
        if b == b'/' {
            slash_count += 1;
            // Segments: 1:/api 2:/browser 3:/proxy 4:/:scheme 5:/:host 6:/:port 7:/...
            if slash_count == 7 {
                return &full_path[idx..];
            }
        }
    }
    "/"
}

/// Removes Harness2000's remote tunnel session cookie before forwarding `Cookie` to a local app.
fn strip_tunnel_session_cookie(cookie_header: &str) -> Option<String> {
    let kept: Vec<&str> = cookie_header
        .split(';')
        .map(str::trim)
        .filter(|pair| {
            if pair.is_empty() {
                return false;
            }
            let name = pair.split('=').next().unwrap_or("").trim();
            !name.eq_ignore_ascii_case(SESSION_COOKIE_NAME)
        })
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("; "))
    }
}

/// Translates tunnel/Harness `Origin` or `Referer` headers back into the upstream target origin.
fn rewrite_request_origin_or_referer(
    raw: &str,
    proxy_prefix: &str,
    target: &ProxyTarget,
    is_origin: bool,
) -> Option<String> {
    if is_origin {
        // Local dev servers check Origin against their own origin for CORS/CSRF.
        return Some(target.origin());
    }
    let parsed = Url::parse(raw).ok()?;
    let path = parsed.path();
    let rest = path.strip_prefix(proxy_prefix)?;
    let normalized_rest = if rest.is_empty() { "/" } else { rest };
    let mut rebuilt = format!("{}{}", target.origin(), normalized_rest);
    if let Some(q) = parsed.query() {
        rebuilt.push('?');
        rebuilt.push_str(q);
    }
    Some(rebuilt)
}

/// Rewrites `Location` headers on redirects so localhost navigation remains inside the proxy.
fn rewrite_location_header(location: &str, proxy_prefix: &str, _target: &ProxyTarget) -> String {
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.starts_with(PROXY_BASE_PATH) {
        return trimmed.to_string();
    }
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        return format!("{proxy_prefix}{trimmed}");
    }
    if let Ok(url) = Url::parse(trimmed) {
        let scheme = url.scheme().to_ascii_lowercase();
        if scheme == "http" || scheme == "https" {
            if let Some(host) = url.host_str() {
                let host_lower = host.to_ascii_lowercase();
                if host_lower == "localhost" || host_lower == "127.0.0.1" {
                    let port = url.port_or_known_default().unwrap_or(80);
                    let mut out = format!(
                        "{PROXY_BASE_PATH}/{scheme}/{host_lower}/{port}{}",
                        url.path()
                    );
                    if let Some(q) = url.query() {
                        out.push('?');
                        out.push_str(q);
                    }
                    if let Some(f) = url.fragment() {
                        out.push('#');
                        out.push_str(f);
                    }
                    return out;
                }
            }
        }
    }
    trimmed.to_string()
}

/// Scopes upstream `Set-Cookie` headers under the proxy prefix and clears `Domain`/`Secure`.
fn rewrite_set_cookie_header(raw: &str, proxy_prefix: &str) -> String {
    let mut parts = raw.split(';');
    let Some(first) = parts.next() else {
        return raw.to_string();
    };
    let mut out = vec![first.trim().to_string()];
    let mut has_path = false;

    for attr in parts {
        let trimmed = attr.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("domain=") || lower == "secure" {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("path") {
                has_path = true;
                let p = v.trim();
                let scoped = if p.is_empty() || p == "/" {
                    format!("{proxy_prefix}/")
                } else if p.starts_with(PROXY_BASE_PATH) {
                    p.to_string()
                } else if p.starts_with('/') {
                    format!("{proxy_prefix}{p}")
                } else {
                    format!("{proxy_prefix}/{p}")
                };
                out.push(format!("Path={scoped}"));
                continue;
            }
            if k.trim().eq_ignore_ascii_case("samesite") && v.trim().eq_ignore_ascii_case("strict")
            {
                out.push("SameSite=Lax".to_string());
                continue;
            }
        }
        out.push(trimmed.to_string());
    }

    if !has_path {
        out.push(format!("Path={proxy_prefix}/"));
    }

    out.join("; ")
}

/// Rewrites a single URL attribute value when it points to root-relative or the proxied origin.
fn rewrite_url_for_proxy(raw: &str, proxy_prefix: &str, target: &ProxyTarget) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
        || trimmed.starts_with("javascript:")
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with("tel:")
        || trimmed.starts_with("//")
        || trimmed.starts_with(PROXY_BASE_PATH)
    {
        return None;
    }

    if trimmed.starts_with('/') {
        return Some(format!("{proxy_prefix}{trimmed}"));
    }

    let origin = target.origin();
    let alt_origin = target.alt_loopback_origin();
    for base in [&origin, &alt_origin] {
        if let Some(rest) = strip_origin_prefix(trimmed, base) {
            return Some(format!("{proxy_prefix}{rest}"));
        }
    }

    None
}

fn strip_origin_prefix<'a>(url: &'a str, origin: &str) -> Option<&'a str> {
    if url.len() < origin.len() {
        return None;
    }
    if !url.is_char_boundary(origin.len()) {
        return None;
    }
    if !url[..origin.len()].eq_ignore_ascii_case(origin) {
        return None;
    }
    let rest = &url[origin.len()..];
    if rest.is_empty() {
        Some("/")
    } else if rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('#') {
        Some(rest)
    } else {
        None
    }
}

/// Builds the lightweight runtime shim injected into proxied HTML documents so SPA API calls
/// (`fetch`, `XHR`, `EventSource`, `sendBeacon`, `history`, dynamic links/assets) stay inside the proxy.
fn build_proxy_runtime_shim(proxy_prefix: &str, target: &ProxyTarget) -> String {
    let prefix_json = serde_json::to_string(proxy_prefix).unwrap_or_else(|_| "\"\"".to_string());
    let origin_json =
        serde_json::to_string(&target.origin()).unwrap_or_else(|_| "\"\"".to_string());
    let alt_origin_json =
        serde_json::to_string(&target.alt_loopback_origin()).unwrap_or_else(|_| "\"\"".to_string());

    format!(
        r##"<script data-h2k-proxy-shim="1">(function(){{
var P={prefix_json},O={origin_json},A={alt_origin_json};
function rw(u){{
  if(typeof u!=="string")return u;
  var t=u.trim();
  if(!t||t[0]==="#"||t.indexOf(P)===0||t.indexOf("/api/browser/proxy/")===0)return u;
  if(t[0]==="/"&&t[1]!=="/")return P+t;
  var l=t.toLowerCase(),ol=O.toLowerCase(),al=A.toLowerCase();
  if(l===ol||l.indexOf(ol+"/")===0||l.indexOf(ol+"?")===0||l.indexOf(ol+"#")===0){{
    var r=t.slice(O.length);return P+(r||"/");
  }}
  if(l===al||l.indexOf(al+"/")===0||l.indexOf(al+"?")===0||l.indexOf(al+"#")===0){{
    var r2=t.slice(A.length);return P+(r2||"/");
  }}
  return u;
}}
try{{
  var origFetch=window.fetch;
  if(typeof origFetch==="function"){{
    window.fetch=function(input,init){{
      if(typeof input==="string"){{input=rw(input);}}
      else if(input instanceof URL){{input=rw(input.href);}}
      else if(typeof Request!=="undefined"&&input instanceof Request){{
        var nu=rw(input.url);
        if(nu!==input.url){{input=new Request(nu,input);}}
      }}
      return origFetch.call(this,input,init);
    }};
  }}
}}catch(e){{}}
try{{
  var origOpen=XMLHttpRequest.prototype.open;
  XMLHttpRequest.prototype.open=function(m,u){{
    var args=Array.prototype.slice.call(arguments);
    if(typeof u==="string")args[1]=rw(u);
    else if(u&&typeof u.href==="string")args[1]=rw(u.href);
    return origOpen.apply(this,args);
  }};
}}catch(e){{}}
try{{
  if(typeof window.EventSource==="function"){{
    var OrigES=window.EventSource;
    window.EventSource=function(u,cfg){{return new OrigES(typeof u==="string"?rw(u):u,cfg);}};
    window.EventSource.prototype=OrigES.prototype;
  }}
}}catch(e){{}}
try{{
  if(navigator&&typeof navigator.sendBeacon==="function"){{
    var origBeacon=navigator.sendBeacon.bind(navigator);
    navigator.sendBeacon=function(u,d){{return origBeacon(typeof u==="string"?rw(u):u,d);}};
  }}
}}catch(e){{}}
try{{
  var origPush=history.pushState,origRepl=history.replaceState;
  history.pushState=function(s,t,u){{return origPush.call(this,s,t,typeof u==="string"?rw(u):u);}};
  history.replaceState=function(s,t,u){{return origRepl.call(this,s,t,typeof u==="string"?rw(u):u);}};
}}catch(e){{}}
try{{
  var origWinOpen=window.open;
  if(typeof origWinOpen==="function"){{
    window.open=function(u,t,f){{return origWinOpen.call(this,typeof u==="string"?rw(u):u,t,f);}};
  }}
}}catch(e){{}}
try{{
  var origSetAttr=Element.prototype.setAttribute;
  Element.prototype.setAttribute=function(k,v){{
    if(typeof k==="string"&&typeof v==="string"){{
      var kl=k.toLowerCase();
      if(kl==="src"||kl==="href"||kl==="action"||kl==="formaction"||kl==="poster")v=rw(v);
    }}
    return origSetAttr.call(this,k,v);
  }};
  function patchProp(ctor,prop){{
    if(!ctor||!ctor.prototype)return;
    var d=Object.getOwnPropertyDescriptor(ctor.prototype,prop);
    if(!d||!d.set||!d.configurable)return;
    Object.defineProperty(ctor.prototype,prop,{{
      configurable:true,enumerable:d.enumerable,get:d.get,
      set:function(v){{return d.set.call(this,typeof v==="string"?rw(v):v);}}
    }});
  }}
  patchProp(window.HTMLScriptElement,"src");
  patchProp(window.HTMLImageElement,"src");
  patchProp(window.HTMLLinkElement,"href");
  patchProp(window.HTMLAnchorElement,"href");
  patchProp(window.HTMLFormElement,"action");
  patchProp(window.HTMLIFrameElement,"src");
}}catch(e){{}}
document.addEventListener("click",function(ev){{
  var el=ev.target&&ev.target.closest?ev.target.closest("a[href]"):null;
  if(!el)return;
  var raw=el.getAttribute("href");
  if(!raw)return;
  var next=rw(raw);
  if(next!==raw)el.setAttribute("href",next);
}},true);
document.addEventListener("submit",function(ev){{
  var f=ev.target;
  if(!f||!f.getAttribute)return;
  var raw=f.getAttribute("action");
  if(raw){{
    var next=rw(raw);
    if(next!==raw)f.setAttribute("action",next);
  }}
}},true);
}})();</script>"##
    )
}

/// Rewrites root-relative and same-origin URLs inside proxied HTML documents and injects the
/// runtime fetch/XHR/navigation shim right inside `<head>`.
fn rewrite_proxied_html(html: &str, proxy_prefix: &str, target: &ProxyTarget) -> String {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(html.len() + 2048);
    let mut i = 0;
    let mut shim_inserted = false;
    let shim = build_proxy_runtime_shim(proxy_prefix, target);

    while i < len {
        let Some(rel_lt) = html[i..].find('<') else {
            out.push_str(&html[i..]);
            break;
        };
        let lt = i + rel_lt;
        out.push_str(&html[i..lt]);

        if html[lt..].starts_with("<!--") {
            if let Some(end_rel) = html[lt + 4..].find("-->") {
                let end = lt + 4 + end_rel + 3;
                out.push_str(&html[lt..end]);
                i = end;
                continue;
            }
            out.push_str(&html[lt..]);
            break;
        }

        let Some(tag_end) = find_html_tag_end(html, lt) else {
            out.push_str(&html[lt..]);
            break;
        };
        let tag_slice = &html[lt..=tag_end];
        let tag_name = extract_html_tag_name(tag_slice);

        // Skip raw-text element bodies (`<script>`, `<textarea>`, `<title>`) and rewrite `<style>`.
        if let Some(raw_tag) = tag_name.as_deref().filter(|t| {
            matches!(*t, "script" | "style" | "textarea" | "title") && !tag_slice.starts_with("</")
        }) {
            let rewritten_open = rewrite_html_tag_attrs(tag_slice, proxy_prefix, target);
            out.push_str(&rewritten_open);
            let body_start = tag_end + 1;
            let close_needle = format!("</{raw_tag}");
            if let Some(close_start) = find_ascii_case_insensitive(&html[body_start..], &close_needle)
            {
                let abs_close = body_start + close_start;
                let inner = &html[body_start..abs_close];
                if raw_tag == "style" {
                    out.push_str(&rewrite_proxied_css(inner, proxy_prefix, target));
                } else {
                    out.push_str(inner);
                }
                i = abs_close;
            } else {
                out.push_str(&html[body_start..]);
                break;
            }
            continue;
        }

        let rewritten_tag = rewrite_html_tag_attrs(tag_slice, proxy_prefix, target);
        out.push_str(&rewritten_tag);

        if !shim_inserted
            && !tag_slice.starts_with("</")
            && matches!(tag_name.as_deref(), Some("head"))
        {
            out.push_str(&shim);
            shim_inserted = true;
        }

        i = tag_end + 1;
    }

    if !shim_inserted {
        // Fallback when HTML fragment lacks `<head>`: inject right after `<!DOCTYPE ...>` or at top.
        if let Some(pos) = find_doctype_end(&out) {
            let mut prefixed = String::with_capacity(out.len() + shim.len());
            prefixed.push_str(&out[..pos]);
            prefixed.push_str(&shim);
            prefixed.push_str(&out[pos..]);
            return prefixed;
        }
        return format!("{shim}{out}");
    }

    out
}

fn find_doctype_end(html: &str) -> Option<usize> {
    let trimmed_start = html.len() - html.trim_start().len();
    let rest = &html[trimmed_start..];
    if rest.len() >= 9 && rest[..9].eq_ignore_ascii_case("<!doctype") {
        let rel_end = rest.find('>')?;
        Some(trimmed_start + rel_end + 1)
    } else {
        None
    }
}

fn find_html_tag_end(html: &str, lt: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = lt + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn extract_html_tag_name(tag: &str) -> Option<String> {
    let rest = tag.strip_prefix('<')?;
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    if rest.starts_with('!') || rest.starts_with('?') {
        return None;
    }
    let end = rest
        .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_ascii_lowercase())
}

fn find_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    for i in 0..=(h.len() - n.len()) {
        if h[i..i + n.len()]
            .iter()
            .zip(n.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return Some(i);
        }
    }
    None
}

fn rewrite_html_tag_attrs(tag: &str, proxy_prefix: &str, target: &ProxyTarget) -> String {
    if tag.starts_with("</") || tag.starts_with("<!") || tag.starts_with("<?") {
        return tag.to_string();
    }
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let mut i = 1;
    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }
    let mut out = String::with_capacity(tag.len() + 64);
    out.push_str(&tag[..i]);

    while i < len {
        let ws_start = i;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        out.push_str(&tag[ws_start..i]);
        if i >= len || bytes[i] == b'>' || bytes[i] == b'/' {
            out.push_str(&tag[i..]);
            break;
        }

        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = &tag[name_start..i];
        out.push_str(attr_name);

        let eq_ws_start = i;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            out.push_str(&tag[eq_ws_start..i]);
            continue;
        }
        i += 1;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        out.push_str(&tag[eq_ws_start..i]);
        if i >= len {
            break;
        }

        let (quote, val_start, val_end, next_i) = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let vs = i + 1;
            let mut ve = vs;
            while ve < len && bytes[ve] != q {
                ve += 1;
            }
            let ni = if ve < len { ve + 1 } else { ve };
            (Some(q as char), vs, ve, ni)
        } else {
            let vs = i;
            let mut ve = vs;
            while ve < len && !bytes[ve].is_ascii_whitespace() && bytes[ve] != b'>' {
                ve += 1;
            }
            (None, vs, ve, ve)
        };

        let val = &tag[val_start..val_end];
        let lower_name = attr_name.to_ascii_lowercase();
        let rewritten_val = if matches!(
            lower_name.as_str(),
            "href" | "src" | "action" | "poster" | "data" | "formaction"
        ) {
            rewrite_url_for_proxy(val, proxy_prefix, target)
        } else if lower_name == "srcset" {
            rewrite_srcset_for_proxy(val, proxy_prefix, target)
        } else {
            None
        };

        if let Some(q) = quote {
            out.push(q);
            out.push_str(rewritten_val.as_deref().unwrap_or(val));
            if val_end < len {
                out.push(q);
            }
        } else {
            out.push_str(rewritten_val.as_deref().unwrap_or(val));
        }
        i = next_i;
    }

    out
}

fn rewrite_srcset_for_proxy(val: &str, proxy_prefix: &str, target: &ProxyTarget) -> Option<String> {
    let mut changed = false;
    let mut parts = Vec::new();
    for entry in val.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            parts.push(entry.to_string());
            continue;
        }
        let mut iter = trimmed.splitn(2, char::is_whitespace);
        let url_part = iter.next().unwrap_or("");
        let desc_part = iter.next();
        if let Some(rewritten) = rewrite_url_for_proxy(url_part, proxy_prefix, target) {
            changed = true;
            if let Some(desc) = desc_part {
                parts.push(format!("{rewritten} {}", desc.trim()));
            } else {
                parts.push(rewritten);
            }
        } else {
            parts.push(trimmed.to_string());
        }
    }
    if changed {
        Some(parts.join(", "))
    } else {
        None
    }
}

/// Rewrites `url(/...)`, `url(origin/...)`, and `@import "/..."` inside CSS files while skipping comments.
fn rewrite_proxied_css(css: &str, proxy_prefix: &str, target: &ProxyTarget) -> String {
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(css.len() + 64);
    let mut i = 0;

    while i < len {
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            if let Some(rel_end) = css[i + 2..].find("*/") {
                let end = i + 2 + rel_end + 2;
                out.push_str(&css[i..end]);
                i = end;
                continue;
            }
            out.push_str(&css[i..]);
            break;
        }

        if i + 4 <= len
            && css[i..i + 4].eq_ignore_ascii_case("url(")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            out.push_str(&css[i..i + 4]);
            i += 4;
            let ws_start = i;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            out.push_str(&css[ws_start..i]);
            if i >= len {
                break;
            }

            if bytes[i] == b'"' || bytes[i] == b'\'' {
                let q = bytes[i];
                let vs = i + 1;
                let mut ve = vs;
                while ve < len && bytes[ve] != q {
                    ve += 1;
                }
                let raw_url = &css[vs..ve];
                out.push(q as char);
                if let Some(rewritten) = rewrite_url_for_proxy(raw_url, proxy_prefix, target) {
                    out.push_str(&rewritten);
                } else {
                    out.push_str(raw_url);
                }
                if ve < len {
                    out.push(q as char);
                    i = ve + 1;
                } else {
                    i = ve;
                }
            } else {
                let vs = i;
                let mut ve = vs;
                while ve < len && bytes[ve] != b')' {
                    ve += 1;
                }
                let raw_url = css[vs..ve].trim();
                if let Some(rewritten) = rewrite_url_for_proxy(raw_url, proxy_prefix, target) {
                    out.push_str(&rewritten);
                } else {
                    out.push_str(&css[vs..ve]);
                }
                i = ve;
            }
            continue;
        }

        if i + 7 <= len && css[i..i + 7].eq_ignore_ascii_case("@import") {
            let after_kw = i + 7;
            if after_kw < len && bytes[after_kw].is_ascii_whitespace() {
                let mut p = after_kw;
                while p < len && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if p < len && (bytes[p] == b'"' || bytes[p] == b'\'') {
                    let q = bytes[p];
                    let vs = p + 1;
                    let mut ve = vs;
                    while ve < len && bytes[ve] != q {
                        ve += 1;
                    }
                    let raw_url = &css[vs..ve];
                    out.push_str(&css[i..=p]);
                    if let Some(rewritten) = rewrite_url_for_proxy(raw_url, proxy_prefix, target) {
                        out.push_str(&rewritten);
                    } else {
                        out.push_str(raw_url);
                    }
                    if ve < len {
                        out.push(q as char);
                        i = ve + 1;
                    } else {
                        i = ve;
                    }
                    continue;
                }
            }
        }

        let ch = css[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Rewrites root-relative ES module imports (e.g. Vite `/@vite/client`, `/src/main.tsx`) inside JS files.
fn rewrite_proxied_js(js: &str, proxy_prefix: &str) -> String {
    static STATIC_IMPORT_RE: OnceLock<Regex> = OnceLock::new();
    static DYNAMIC_IMPORT_RE: OnceLock<Regex> = OnceLock::new();

    let static_re = STATIC_IMPORT_RE.get_or_init(|| {
        Regex::new(r#"(?m)(^|[\s;,{}()\]])(from|import)(\s*)(['"])(/[^'"\\\r\n]*)(['"])"#)
            .expect("valid static import regex")
    });
    let dynamic_re = DYNAMIC_IMPORT_RE.get_or_init(|| {
        Regex::new(r#"(?m)(^|[^.\w$])(import\s*\(\s*)(['"])(/[^'"\\\r\n]*)(['"])"#)
            .expect("valid dynamic import regex")
    });

    let pass1 = static_re.replace_all(js, |caps: &regex::Captures| {
        let lead = &caps[1];
        let kw = &caps[2];
        let ws = &caps[3];
        let q1 = &caps[4];
        let path = &caps[5];
        let q2 = &caps[6];
        if q1 != q2 || path.starts_with("//") || path.starts_with(PROXY_BASE_PATH) {
            return caps[0].to_string();
        }
        format!("{lead}{kw}{ws}{q1}{proxy_prefix}{path}{q2}")
    });

    dynamic_re
        .replace_all(&pass1, |caps: &regex::Captures| {
            let lead = &caps[1];
            let call = &caps[2];
            let q1 = &caps[3];
            let path = &caps[4];
            let q2 = &caps[5];
            if q1 != q2 || path.starts_with("//") || path.starts_with(PROXY_BASE_PATH) {
                return caps[0].to_string();
            }
            format!("{lead}{call}{q1}{proxy_prefix}{path}{q2}")
        })
        .into_owned()
}

fn plain_error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({
            "error": message,
        })),
    )
        .into_response()
}

fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn upstream_unreachable_response(
    target: &ProxyTarget,
    detail: &str,
    wants_html: bool,
) -> Response {
    let origin = target.origin();
    if !wants_html {
        return (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "error": format!("Could not connect to {origin}"),
                "detail": detail,
            })),
        )
            .into_response();
    }

    let safe_origin = html_escape(&origin);
    let safe_detail = html_escape(detail);
    let html = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>Localhost Unreachable</title>
<style>
  html, body {{
    margin: 0;
    height: 100%;
    background: #1a1b26;
    color: #c0caf5;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    display: flex;
    align-items: center;
    justify-content: center;
  }}
  .card {{
    max-width: 420px;
    margin: 24px;
    padding: 20px 24px;
    background: #1e202e;
    border: 1px solid #2f334d;
    border-radius: 10px;
  }}
  h1 {{
    margin: 0 0 8px;
    font-size: 15px;
    font-weight: 600;
    color: #c0caf5;
  }}
  p {{
    margin: 0 0 10px;
    font-size: 13px;
    line-height: 1.5;
    color: #a9b1d6;
  }}
  code {{
    font-family: ui-monospace, SFMono-Regular, Consolas, monospace;
    font-size: 12px;
    color: #7dcfff;
  }}
  .detail {{
    margin: 12px 0 0;
    padding-top: 10px;
    border-top: 1px solid #2f334d;
    font-size: 11.5px;
    color: #787c99;
    word-break: break-word;
  }}
</style>
</head>
<body>
  <div class="card">
    <h1>Could not reach local server</h1>
    <p>Harness2000 could not connect to <code>{safe_origin}</code>. Verify the server is running on your PC and press Reload.</p>
    <p class="detail">{safe_detail}</p>
  </div>
</body>
</html>"#
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    (StatusCode::BAD_GATEWAY, headers, Body::from(html)).into_response()
}

#[cfg(windows)]
fn discover_local_ports(harness_port: u16) -> Vec<LocalPortInfo> {
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const NO_ERROR: u32 = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcpRowOwnerPid {
        dw_state: u32,
        dw_local_addr: u32,
        dw_local_port: u32,
        dw_remote_addr: u32,
        dw_remote_port: u32,
        dw_owning_pid: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibTcp6RowOwnerPid {
        uc_local_addr: [u8; 16],
        dw_local_scope_id: u32,
        dw_local_port: u32,
        uc_remote_addr: [u8; 16],
        dw_remote_scope_id: u32,
        dw_remote_port: u32,
        dw_state: u32,
        dw_owning_pid: u32,
    }

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(
            p_tcp_table: *mut std::ffi::c_void,
            pdw_size: *mut u32,
            b_order: i32,
            ul_af: u32,
            table_class: u32,
            reserved: u32,
        ) -> u32;
    }

    fn fetch_table(af: u32) -> Vec<u8> {
        let mut size: u32 = 0;
        let rc = unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut size,
                0,
                af,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc != ERROR_INSUFFICIENT_BUFFER && rc != NO_ERROR {
            return Vec::new();
        }
        if size < 4 {
            return Vec::new();
        }
        for _ in 0..3 {
            let mut buf = vec![0u8; size as usize + 4096];
            let mut buf_size = buf.len() as u32;
            let rc2 = unsafe {
                GetExtendedTcpTable(
                    buf.as_mut_ptr().cast(),
                    &mut buf_size,
                    0,
                    af,
                    TCP_TABLE_OWNER_PID_LISTENER,
                    0,
                )
            };
            if rc2 == NO_ERROR {
                buf.truncate(buf_size as usize);
                return buf;
            }
            if rc2 == ERROR_INSUFFICIENT_BUFFER {
                size = buf_size;
                continue;
            }
            break;
        }
        Vec::new()
    }

    let current_pid = std::process::id();
    let mut raw_entries: Vec<(u16, u32)> = Vec::new();

    // IPv4 listeners
    let v4_buf = fetch_table(AF_INET);
    if v4_buf.len() >= 4 {
        let count = u32::from_ne_bytes([v4_buf[0], v4_buf[1], v4_buf[2], v4_buf[3]]) as usize;
        let row_size = std::mem::size_of::<MibTcpRowOwnerPid>();
        let max_rows = (v4_buf.len() - 4) / row_size;
        for idx in 0..count.min(max_rows) {
            let ptr = unsafe { v4_buf.as_ptr().add(4 + idx * row_size) as *const MibTcpRowOwnerPid };
            let row = unsafe { std::ptr::read_unaligned(ptr) };
            let ip = Ipv4Addr::from(row.dw_local_addr.to_ne_bytes());
            if ip.is_loopback() || ip.is_unspecified() {
                let port = u16::from_be((row.dw_local_port & 0xFFFF) as u16);
                raw_entries.push((port, row.dw_owning_pid));
            }
        }
    }

    // IPv6 listeners
    let v6_buf = fetch_table(AF_INET6);
    if v6_buf.len() >= 4 {
        let count = u32::from_ne_bytes([v6_buf[0], v6_buf[1], v6_buf[2], v6_buf[3]]) as usize;
        let row_size = std::mem::size_of::<MibTcp6RowOwnerPid>();
        let max_rows = (v6_buf.len() - 4) / row_size;
        for idx in 0..count.min(max_rows) {
            let ptr =
                unsafe { v6_buf.as_ptr().add(4 + idx * row_size) as *const MibTcp6RowOwnerPid };
            let row = unsafe { std::ptr::read_unaligned(ptr) };
            let ip = Ipv6Addr::from(row.uc_local_addr);
            if ip.is_loopback() || ip.is_unspecified() {
                let port = u16::from_be((row.dw_local_port & 0xFFFF) as u16);
                raw_entries.push((port, row.dw_owning_pid));
            }
        }
    }

    let mut pid_names: BTreeMap<u32, String> = BTreeMap::new();
    let unique_pids: HashSet<u32> = raw_entries.iter().map(|(_, pid)| *pid).collect();
    for pid in unique_pids {
        pid_names.insert(pid, query_process_name(pid));
    }

    let mut by_port: BTreeMap<u16, LocalPortInfo> = BTreeMap::new();
    for (port, pid) in raw_entries {
        if port == 0 || pid == 0 || pid == 4 || pid == current_pid {
            continue;
        }
        if harness_port != 0 && port == harness_port {
            continue;
        }
        if is_noisy_system_port(port) {
            continue;
        }
        let process_name = pid_names.get(&pid).cloned().unwrap_or_default();
        if is_noisy_system_process(&process_name) {
            continue;
        }

        let url = if port == 443 {
            "https://localhost".to_string()
        } else if port == 80 {
            "http://localhost".to_string()
        } else {
            format!("http://localhost:{port}")
        };

        by_port
            .entry(port)
            .and_modify(|existing| {
                if existing.process_name.is_empty() && !process_name.is_empty() {
                    existing.process_name = process_name.clone();
                    existing.pid = pid;
                }
            })
            .or_insert(LocalPortInfo {
                port,
                host: "localhost".to_string(),
                url,
                pid,
                process_name,
            });
    }

    by_port.into_values().collect()
}

#[cfg(windows)]
fn query_process_name(pid: u32) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle == 0 {
        return String::new();
    }

    let mut buf = [0u16; 512];
    let mut size = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) };
    unsafe { CloseHandle(handle) };
    if ok == 0 || size == 0 {
        return String::new();
    }

    let full = String::from_utf16_lossy(&buf[..size as usize]);
    let file_name = full
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(&full);
    file_name
        .strip_suffix(".exe")
        .or_else(|| file_name.strip_suffix(".EXE"))
        .unwrap_or(file_name)
        .to_string()
}

#[cfg(not(windows))]
fn discover_local_ports(_harness_port: u16) -> Vec<LocalPortInfo> {
    Vec::new()
}

fn is_noisy_system_port(port: u16) -> bool {
    matches!(port, 135 | 137 | 138 | 139 | 445 | 5040 | 7680)
}

fn is_noisy_system_process(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "system"
            | "svchost"
            | "lsass"
            | "services"
            | "wininit"
            | "spoolsv"
            | "msmpeng"
            | "dashost"
            | "wlanext"
            | "runtimebroker"
            | "searchindexer"
            | "wmiprvse"
            | "sihost"
            | "ctfmon"
            | "taskhostw"
            | "dwm"
            | "csrss"
            | "smss"
            | "fontdrvhost"
            | "registry"
            | "memory compression"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        routing::{get, post},
        Router,
    };
    use tower::ServiceExt;

    #[test]
    fn validate_target_blocks_non_localhost_and_harness_port() {
        assert!(validate_proxy_target("http", "localhost", 3000, 8377).is_ok());
        assert!(validate_proxy_target("HTTPS", "127.0.0.1", 8443, 8377).is_ok());
        assert!(validate_proxy_target("ftp", "localhost", 3000, 8377).is_err());
        assert!(validate_proxy_target("http", "example.com", 80, 8377).is_err());
        assert!(validate_proxy_target("http", "localhost.evil.com", 80, 8377).is_err());
        assert!(validate_proxy_target("http", "192.168.1.10", 8080, 8377).is_err());
        assert!(validate_proxy_target("http", "localhost", 0, 8377).is_err());
        assert!(validate_proxy_target("http", "localhost", 8377, 8377).is_err());
    }

    #[test]
    fn strips_only_harness_tunnel_session_cookie() {
        let filtered = strip_tunnel_session_cookie("session=abc; h2k_session=secret123; theme=dark");
        assert_eq!(filtered.as_deref(), Some("session=abc; theme=dark"));
        assert_eq!(strip_tunnel_session_cookie("h2k_session=only"), None);
    }

    #[test]
    fn rewrites_location_and_set_cookie_headers() {
        let target = ProxyTarget {
            scheme: "http".into(),
            host: "localhost".into(),
            port: 3000,
        };
        let prefix = target.proxy_prefix();

        assert_eq!(
            rewrite_location_header("/login?next=/app", &prefix, &target),
            "/api/browser/proxy/http/localhost/3000/login?next=/app"
        );
        assert_eq!(
            rewrite_location_header("http://localhost:3000/dashboard#top", &prefix, &target),
            "/api/browser/proxy/http/localhost/3000/dashboard#top"
        );
        assert_eq!(
            rewrite_location_header("https://example.com/oauth", &prefix, &target),
            "https://example.com/oauth"
        );

        let cookie = rewrite_set_cookie_header(
            "sid=xyz; Domain=localhost; Path=/; Secure; HttpOnly; SameSite=Strict",
            &prefix,
        );
        assert!(cookie.contains("sid=xyz"));
        assert!(cookie.contains("Path=/api/browser/proxy/http/localhost/3000/"));
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Lax"));
        assert!(!cookie.contains("Domain="));
        assert!(!cookie.contains("Secure"));
    }

    #[test]
    fn rewrites_html_attrs_styles_and_injects_shim() {
        let target = ProxyTarget {
            scheme: "http".into(),
            host: "localhost".into(),
            port: 5173,
        };
        let prefix = target.proxy_prefix();
        let html = r#"<!doctype html><html><head><link rel="stylesheet" href="/assets/app.css"><style>body{background:url('/img/bg.png');}</style></head><body><a href="/about">About</a><img src="http://localhost:5173/logo.svg" srcset="/a.png 1x, https://cdn.test/b.png 2x"><script type="module" src="/src/main.tsx"></script><script>const s = "<a href='/untouched'>";</script></body></html>"#;

        let out = rewrite_proxied_html(html, &prefix, &target);
        assert!(out.contains(r#"<head><script data-h2k-proxy-shim="1">"#));
        assert!(out.contains(r#"href="/api/browser/proxy/http/localhost/5173/assets/app.css""#));
        assert!(out.contains("url('/api/browser/proxy/http/localhost/5173/img/bg.png')"));
        assert!(out.contains(r#"href="/api/browser/proxy/http/localhost/5173/about""#));
        assert!(out.contains(r#"src="/api/browser/proxy/http/localhost/5173/logo.svg""#));
        assert!(out.contains(r#"srcset="/api/browser/proxy/http/localhost/5173/a.png 1x, https://cdn.test/b.png 2x""#));
        assert!(out.contains(r#"src="/api/browser/proxy/http/localhost/5173/src/main.tsx""#));
        assert!(out.contains(r#"const s = "<a href='/untouched'>";"#));
    }

    #[test]
    fn rewrites_css_and_js_esm_root_imports() {
        let target = ProxyTarget {
            scheme: "http".into(),
            host: "127.0.0.1".into(),
            port: 3000,
        };
        let prefix = target.proxy_prefix();

        let css = r#"/* url('/comment.png') */ @import "/base.css"; .a { background: url(/bg.png); } .b { background: url("https://cdn.example/x.png"); }"#;
        let out_css = rewrite_proxied_css(css, &prefix, &target);
        assert!(out_css.contains("/* url('/comment.png') */"));
        assert!(out_css.contains(r#"@import "/api/browser/proxy/http/127.0.0.1/3000/base.css";"#));
        assert!(out_css.contains("url(/api/browser/proxy/http/127.0.0.1/3000/bg.png)"));
        assert!(out_css.contains(r#"url("https://cdn.example/x.png")"#));

        let js = r#"import "/@vite/client";
import App from "/src/App.tsx";
const mod = await import("/src/chunk.js");
const ext = await import("https://cdn.test/a.js");
obj.import("/ignore-method");"#;
        let out_js = rewrite_proxied_js(js, &prefix);
        assert!(out_js.contains(r#"import "/api/browser/proxy/http/127.0.0.1/3000/@vite/client";"#));
        assert!(out_js.contains(r#"import App from "/api/browser/proxy/http/127.0.0.1/3000/src/App.tsx";"#));
        assert!(out_js.contains(r#"await import("/api/browser/proxy/http/127.0.0.1/3000/src/chunk.js")"#));
        assert!(out_js.contains(r#"await import("https://cdn.test/a.js")"#));
        assert!(out_js.contains(r#"obj.import("/ignore-method");"#));
    }

    async fn build_test_app() -> (Router, AppState) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("migrations");
        let tmp = std::env::temp_dir().join(format!("h2k_browser_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("tmp dir");
        let remote = std::sync::Arc::new(
            crate::remote::RemoteManager::init(&pool, &tmp)
                .await
                .expect("remote init"),
        );
        let state = AppState::new(pool, tmp.join("snaps"), tmp.join("att"), tmp)
            .with_remote(remote)
            .with_server_port(8377);
        let app = crate::api::router(state.clone());
        (app, state)
    }

    #[tokio::test]
    async fn proxy_end_to_end_html_post_redirect_loop_ssrf_and_tunnel_auth() {
        let upstream_app = Router::new()
            .route(
                "/",
                get(|headers: HeaderMap| async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let mut res_headers = HeaderMap::new();
                    res_headers.insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("text/html; charset=utf-8"),
                    );
                    res_headers.insert(
                        header::HeaderName::from_static("x-frame-options"),
                        HeaderValue::from_static("DENY"),
                    );
                    res_headers.insert(
                        header::SET_COOKIE,
                        HeaderValue::from_static("app_sid=42; Path=/; Secure; SameSite=Strict"),
                    );
                    (
                        StatusCode::OK,
                        res_headers,
                        format!(
                            "<html><head><link href=\"/app.css\"></head><body>cookie={cookie}</body></html>"
                        ),
                    )
                }),
            )
            .route(
                "/echo",
                post(|body: String| async move {
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        format!(r#"{{"received":{}}}"#, serde_json::to_string(&body).unwrap()),
                    )
                }),
            )
            .route(
                "/go",
                get(|| async {
                    let mut h = HeaderMap::new();
                    h.insert(header::LOCATION, HeaderValue::from_static("/landing?ok=1"));
                    (StatusCode::FOUND, h, Body::empty())
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let port = listener.local_addr().unwrap().port();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, upstream_app).await;
        });

        let (app, _state) = build_test_app().await;

        // 1. No-slash GET redirects to trailing slash
        let res_noslash = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/browser/proxy/http/127.0.0.1/{port}?k=1"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_noslash.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            res_noslash.headers().get(header::LOCATION).unwrap(),
            &format!("/api/browser/proxy/http/127.0.0.1/{port}/?k=1")
        );

        // 2. Proxied GET HTML strips X-Frame-Options, strips h2k_session cookie, rewrites Set-Cookie + HTML + injects shim
        let res_html = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/browser/proxy/http/127.0.0.1/{port}/"))
                    .header(header::COOKIE, "h2k_session=topsecret; user_pref=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_html.status(), StatusCode::OK);
        assert!(res_html.headers().get("x-frame-options").is_none());
        let set_cookie = res_html
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set_cookie.contains(&format!("Path=/api/browser/proxy/http/127.0.0.1/{port}/")));
        assert!(!set_cookie.contains("Secure"));
        let body = String::from_utf8(
            to_bytes(res_html.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("cookie=user_pref=1"));
        assert!(!body.contains("topsecret"));
        assert!(body.contains(&format!(
            "href=\"/api/browser/proxy/http/127.0.0.1/{port}/app.css\""
        )));
        assert!(body.contains("data-h2k-proxy-shim=\"1\""));

        // 3. Proxied POST forwards JSON body
        let res_post = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/browser/proxy/http/127.0.0.1/{port}/echo"))
                    .header(header::CONTENT_TYPE, "text/plain")
                    .body(Body::from("hello-phone"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_post.status(), StatusCode::OK);
        let post_body = String::from_utf8(
            to_bytes(res_post.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert_eq!(post_body, r#"{"received":"hello-phone"}"#);

        // 4. Redirect Location rewritten into proxy prefix
        let res_redir = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/browser/proxy/http/127.0.0.1/{port}/go"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_redir.status(), StatusCode::FOUND);
        assert_eq!(
            res_redir.headers().get(header::LOCATION).unwrap(),
            &format!("/api/browser/proxy/http/127.0.0.1/{port}/landing?ok=1")
        );

        // 5. SSRF rejection on external host
        let res_ssrf = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/browser/proxy/https/example.com/443/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_ssrf.status(), StatusCode::BAD_REQUEST);

        // 6. Anti-loop header rejection
        let res_loop = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/browser/proxy/http/127.0.0.1/{port}/"))
                    .header(PROXY_LOOP_HEADER, "1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_loop.status(), StatusCode::LOOP_DETECTED);

        // 7. Tunnel request without PIN cookie is rejected with 401
        let mut tunnel_req = axum::http::Request::builder()
            .uri(format!("/api/browser/proxy/http/127.0.0.1/{port}/"))
            .body(Body::empty())
            .unwrap();
        tunnel_req
            .extensions_mut()
            .insert(crate::remote::TunnelRequest {
                client_ip: "203.0.113.10".to_string(),
            });
        let res_unauth = app.clone().oneshot(tunnel_req).await.unwrap();
        assert_eq!(res_unauth.status(), StatusCode::UNAUTHORIZED);

        // 8. Tunnel request WITH valid PIN cookie succeeds and strips h2k_session before upstream
        let mut auth_req = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/api/remote/auth")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!(
                r#"{{"pin":"{}"}}"#,
                crate::remote::DEFAULT_PIN
            )))
            .unwrap();
        auth_req
            .extensions_mut()
            .insert(crate::remote::TunnelRequest {
                client_ip: "203.0.113.10".to_string(),
            });
        let auth_res = app.clone().oneshot(auth_req).await.unwrap();
        assert_eq!(auth_res.status(), StatusCode::OK);
        let session_cookie = auth_res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let mut authed_tunnel_req = axum::http::Request::builder()
            .uri(format!("/api/browser/proxy/http/127.0.0.1/{port}/"))
            .header(header::COOKIE, format!("{session_cookie}; app_k=ok"))
            .body(Body::empty())
            .unwrap();
        authed_tunnel_req
            .extensions_mut()
            .insert(crate::remote::TunnelRequest {
                client_ip: "203.0.113.10".to_string(),
            });
        let res_authed = app.clone().oneshot(authed_tunnel_req).await.unwrap();
        assert_eq!(res_authed.status(), StatusCode::OK);
        let authed_body = String::from_utf8(
            to_bytes(res_authed.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(authed_body.contains("cookie=app_k=ok"));
        assert!(!authed_body.contains(SESSION_COOKIE_NAME));

        // 9. GET /api/browser/ports returns 200 OK JSON array
        let res_ports = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/browser/ports")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_ports.status(), StatusCode::OK);
        let ports_body = to_bytes(res_ports.into_body(), 1024 * 1024).await.unwrap();
        let ports: Vec<LocalPortInfo> = serde_json::from_slice(&ports_body).unwrap();
        assert!(ports.iter().all(|p| p.port != 8377));

        server_task.abort();

        // 10. Unreachable port returns 502 HTML error page when Accept includes text/html
        let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed_listener.local_addr().unwrap().port();
        drop(closed_listener);
        let res_502 = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/browser/proxy/http/127.0.0.1/{closed_port}/"))
                    .header(header::ACCEPT, "text/html,application/xhtml+xml")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_502.status(), StatusCode::BAD_GATEWAY);
        let err_html = String::from_utf8(
            to_bytes(res_502.into_body(), 1024 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(err_html.contains("Could not reach local server"));
    }
}
