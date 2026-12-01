//! Loading browser-exported cookies into a `reqwest` cookie jar.
//!
//! The expected format is the Netscape `cookies.txt` file written by browser
//! extensions (and by `curl -c`). A plain `Cookie: a=b; c=d` header is also
//! accepted so callers can pass cookies from memory.

use anyhow::{Context, Result, bail};
use cookie::Cookie as RawCookie;
use reqwest::header::HeaderValue;
use std::{
    fs,
    path::Path,
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};
use url::Url;

const BASE_URL: &str = "https://smartcourse.hust.edu.cn/";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CookieRecord {
    pub domain: String,
    pub include_subdomains: bool,
    pub path: String,
    pub secure: bool,
    pub expires: i64,
    pub name: String,
    pub value: String,
}

/// Parse the body of a Netscape cookies file.
///
/// Lines beginning with `#` are comments, except `#HttpOnly_`, which is a
/// normal cookie line with an HttpOnly marker.
pub fn parse_netscape_cookies(contents: &str) -> Vec<CookieRecord> {
    let mut out = Vec::new();
    for raw_line in contents.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }

        let line = if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            rest
        } else if line.starts_with('#') {
            continue;
        } else {
            line
        };

        let fields: Vec<&str> = if line.contains('\t') {
            line.split('\t').collect()
        } else {
            line.split_whitespace().collect()
        };
        if fields.len() < 7 {
            log::debug!("skipping malformed cookie line: {line}");
            continue;
        }

        // Values are allowed to contain tabs in theory; keep everything after
        // the sixth separator in the value.
        let name = fields[5].trim();
        if name.is_empty() {
            continue;
        }
        let value = fields[6..].join("\t");

        out.push(CookieRecord {
            domain: fields[0].trim().to_string(),
            include_subdomains: fields[1].trim().eq_ignore_ascii_case("TRUE"),
            path: fields[2].trim().to_string(),
            secure: fields[3].trim().eq_ignore_ascii_case("TRUE"),
            expires: fields[4].trim().parse().unwrap_or(0),
            name: name.to_string(),
            value,
        });
    }
    out
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// One stored cookie. Following browser storage semantics, name, domain,
/// host-only flag and path together identify a cookie, so a sub-app's
/// same-name session cookie never replaces the portal's (or vice versa).
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredCookie {
    name: String,
    value: String,
    /// Lowercase, no leading dot.
    domain: String,
    host_only: bool,
    path: String,
    secure: bool,
    #[allow(dead_code)]
    http_only: bool,
    /// Unix seconds; `None` for session cookies.
    expires: Option<i64>,
}

/// A `reqwest` cookie store with browser cookie-identity semantics.
///
/// `reqwest::cookie::Jar` identifies cookies by name+domain+path only, which
/// merges a host-only cookie with a same-name dot-domain cookie. The platform
/// deliberately uses such pairs (`JSESSIONID`/`route` exist once for the
/// portal and once for the study sub-app), so that merge breaks sessions.
pub struct ScopeAwareJar {
    cookies: RwLock<Vec<StoredCookie>>,
}

fn domain_matches(host: &str, domain: &str) -> bool {
    host == domain
        || (host.len() > domain.len()
            && host.ends_with(domain)
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

fn path_matches(request: &str, cookie_path: &str) -> bool {
    let request = if request.is_empty() { "/" } else { request };
    if request == cookie_path {
        return true;
    }
    if request.starts_with(cookie_path) {
        return cookie_path.ends_with('/')
            || request.as_bytes().get(cookie_path.len()) == Some(&b'/');
    }
    false
}

/// The default path of a cookie set without a Path attribute (RFC 6265 5.1.4).
fn default_path(url: &Url) -> String {
    let path = url.path();
    if !path.starts_with('/') {
        return "/".into();
    }
    match path.rfind('/') {
        Some(0) | None => "/".into(),
        Some(index) => path[..index].into(),
    }
}

/// Read the last syntactically valid Max-Age attribute. Invalid values are
/// ignored so Expires remains the fallback, as required by cookie semantics.
/// Large positive integers saturate at `i64::MAX`; every valid negative age
/// maps to zero because both mean immediate expiration.
fn max_age_seconds(set_cookie: &str) -> Option<i64> {
    set_cookie
        .split(';')
        .skip(1)
        .filter_map(|attribute| {
            let (name, value) = attribute.trim().split_once('=')?;
            if !name.trim().eq_ignore_ascii_case("max-age") {
                return None;
            }
            let value = value.trim();
            let digits = value.strip_prefix('-').unwrap_or(value);
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            if value.starts_with('-') {
                Some(0)
            } else {
                Some(value.parse::<i64>().unwrap_or(i64::MAX))
            }
        })
        .last()
}

impl Default for ScopeAwareJar {
    fn default() -> Self {
        ScopeAwareJar {
            cookies: RwLock::new(Vec::new()),
        }
    }
}

impl ScopeAwareJar {
    /// Build a store from cookie records (a cookies.txt export or a captured
    /// webview session). Records without a domain are scoped to the platform
    /// base URL.
    pub fn from_records(records: impl IntoIterator<Item = CookieRecord>) -> Result<Self> {
        let jar = ScopeAwareJar {
            cookies: RwLock::new(Vec::new()),
        };
        let base_host = Url::parse(BASE_URL)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string));
        let mut count = 0usize;
        for record in records {
            if record.expires != 0 && record.expires < now_unix() {
                continue;
            }
            let domain = record.domain.trim_start_matches('.').to_ascii_lowercase();
            let (domain, host_only) = if domain.is_empty() {
                match &base_host {
                    Some(host) => (host.to_string(), true),
                    None => continue,
                }
            } else {
                let host_only = !record.include_subdomains;
                (domain, host_only)
            };
            jar.upsert_disambiguating(StoredCookie {
                name: record.name,
                value: record.value,
                domain,
                host_only,
                path: if record.path.is_empty() {
                    "/".to_string()
                } else {
                    record.path
                },
                secure: record.secure,
                http_only: false,
                expires: (record.expires != 0).then_some(record.expires),
            });
            count += 1;
        }
        if count == 0 {
            bail!("no cookies found in session");
        }
        Ok(jar)
    }

    fn upsert(&self, cookie: StoredCookie) {
        let mut cookies = self.cookies.write().unwrap();
        match cookies.iter_mut().find(|existing| {
            existing.name == cookie.name
                && existing.domain == cookie.domain
                && existing.host_only == cookie.host_only
                && existing.path == cookie.path
        }) {
            Some(slot) => *slot = cookie,
            None => cookies.push(cookie),
        }
    }

    /// [`Self::upsert`], but a webview capture may report two cookies that a
    /// browser keeps apart while exposing the same name, domain and path:
    /// macOS WKWebView drops the leading dot of dot-domain cookies, so the
    /// host-only flag is not observable through the cookie API. When such a
    /// duplicate arrives, keep both by storing the newer one as a domain
    /// cookie — the effect matches the browser, which sends both cookies and
    /// lets the server pick the sub-app session it expects.
    fn upsert_disambiguating(&self, mut cookie: StoredCookie) {
        {
            let cookies = self.cookies.read().unwrap();
            let collides = cookies.iter().any(|existing| {
                existing.name == cookie.name
                    && existing.domain == cookie.domain
                    && existing.path == cookie.path
                    && existing.value != cookie.value
            });
            if collides {
                cookie.host_only = false;
            }
        }
        self.upsert(cookie);
    }

    pub fn len(&self) -> usize {
        self.cookies.read().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The `Cookie:` header value a browser would send for `url`, ordered by
    /// path specificity then creation order (RFC 6265 5.4).
    pub fn cookie_header_for(&self, url: &Url) -> Option<String> {
        let host = url.host_str()?.to_ascii_lowercase();
        let secure_context =
            url.scheme() == "https" || url.scheme() == "wss" || host == "localhost";
        let path = url.path();
        let now = now_unix();

        let cookies = self.cookies.read().unwrap();
        let mut matched: Vec<&StoredCookie> = cookies
            .iter()
            .filter(|cookie| {
                if cookie.expires.is_some_and(|expires| expires <= now) {
                    return false;
                }
                if cookie.secure && !secure_context {
                    return false;
                }
                let domain_ok = if cookie.host_only {
                    host == cookie.domain
                } else {
                    domain_matches(&host, &cookie.domain)
                };
                domain_ok && path_matches(path, &cookie.path)
            })
            .collect();
        // Stable sort: equal path length keeps insertion order.
        matched.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));

        if matched.is_empty() {
            None
        } else {
            Some(
                matched
                    .iter()
                    .map(|cookie| format!("{}={}", cookie.name, cookie.value))
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        }
    }
}

impl reqwest::cookie::CookieStore for ScopeAwareJar {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let now = now_unix();
        for value in cookie_headers {
            let Ok(text) = value.to_str() else {
                continue;
            };
            let Ok(parsed) = RawCookie::parse(text.to_string()) else {
                continue;
            };
            let expires = match max_age_seconds(text) {
                Some(max_age) if max_age <= 0 => Some(now),
                Some(max_age) => Some(now.saturating_add(max_age)),
                None => parsed.expires_datetime().map(|time| time.unix_timestamp()),
            };
            let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
            let domain_attr = parsed
                .domain()
                .map(|domain| domain.trim_start_matches('.').to_ascii_lowercase());
            // RFC 6265 5.3: a Domain attribute that does not domain-match the
            // request host is ignored, leaving a host-only cookie.
            let (domain, host_only) = match domain_attr {
                Some(domain) if !domain.is_empty() && domain_matches(&host, &domain) => {
                    (domain, false)
                }
                _ => (host.clone(), true),
            };
            let cookie = StoredCookie {
                name: parsed.name().to_string(),
                value: parsed.value().to_string(),
                domain,
                host_only,
                path: parsed
                    .path()
                    .map(str::to_string)
                    .unwrap_or_else(|| default_path(url)),
                secure: parsed.secure().unwrap_or(false),
                http_only: parsed.http_only().unwrap_or(false),
                expires,
            };
            if cookie.expires.is_some_and(|expires| expires <= now) {
                // An already-expired Set-Cookie deletes the stored cookie.
                let mut cookies = self.cookies.write().unwrap();
                cookies.retain(|existing| {
                    !(existing.name == cookie.name
                        && existing.domain == cookie.domain
                        && existing.host_only == cookie.host_only
                        && existing.path == cookie.path)
                });
                continue;
            }
            self.upsert(cookie);
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let header = self.cookie_header_for(url)?;
        HeaderValue::from_str(&header).ok()
    }
}

/// Load a Netscape cookie file into a shared cookie store.
pub fn load_cookie_jar(path: impl AsRef<Path>) -> Result<Arc<ScopeAwareJar>> {
    let path = path.as_ref();
    let contents = fs::read_to_string(path)
        .with_context(|| format!("failed to read cookie file {}", path.display()))?;
    let records = parse_netscape_cookies(&contents);
    if records.is_empty() {
        bail!(
            "no cookies found in {} (expected a Netscape cookies.txt export)",
            path.display()
        );
    }

    let jar = Arc::new(ScopeAwareJar::from_records(records)?);
    log::info!("loaded cookies from {}", path.display());
    Ok(jar)
}

/// Build a shared cookie store from cookies captured from a live browser
/// session (for example the Tauri login webview). Domain, host-only and path
/// attributes are preserved.
pub fn jar_from_records(
    records: impl IntoIterator<Item = CookieRecord>,
) -> Result<Arc<ScopeAwareJar>> {
    Ok(Arc::new(ScopeAwareJar::from_records(records)?))
}

/// Build a store from a raw `Cookie:` header value.
pub fn jar_from_cookie_header(header: &str) -> Result<Arc<ScopeAwareJar>> {
    let header = header
        .trim()
        .strip_prefix("Cookie:")
        .unwrap_or(header.trim());
    let records = header
        .split(';')
        .filter_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| CookieRecord {
                domain: String::new(),
                include_subdomains: false,
                path: String::new(),
                secure: false,
                expires: 0,
                name: name.to_string(),
                value: value.trim().to_string(),
            })
        })
        .collect::<Vec<_>>();
    if records.is_empty() {
        bail!("no cookies found in header");
    }
    Ok(Arc::new(ScopeAwareJar::from_records(records)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_netscape_lines_and_skips_comments() {
        let input = "\
# Netscape HTTP Cookie File
#HttpOnly_.hust.edu.cn\tTRUE\t/\tFALSE\t0\tfid\t1731
smartcourse.hust.edu.cn\tFALSE\t/\tTRUE\t1793258235\twebsite_fid\t42
";
        let cookies = parse_netscape_cookies(input);
        assert_eq!(cookies.len(), 2);
        assert_eq!(cookies[0].name, "fid");
        assert_eq!(cookies[0].domain, ".hust.edu.cn");
        assert_eq!(cookies[0].value, "1731");
        assert!(cookies[1].secure);
        assert_eq!(cookies[1].expires, 1793258235);
    }

    #[test]
    fn expires_old_cookies() {
        let input = "smartcourse.hust.edu.cn\tFALSE\t/\tFALSE\t1\told\tx\n";
        let cookies = parse_netscape_cookies(input);
        assert_eq!(cookies.len(), 1);
    }

    #[test]
    fn builds_jar_from_live_cookie_records() {
        let jar = jar_from_records(vec![CookieRecord {
            domain: "smartcourse.hust.edu.cn".to_string(),
            include_subdomains: false,
            path: "/".to_string(),
            secure: true,
            expires: 0,
            name: "session".to_string(),
            value: "abc123".to_string(),
        }])
        .unwrap();

        let url = Url::parse(BASE_URL).unwrap();
        let header = jar.cookie_header_for(&url).unwrap();
        assert!(header.contains("session=abc123"));
    }

    /// A browser keeps same-name cookies apart when their scope differs
    /// (host-only vs dot-domain, or different paths). The store must keep
    /// them apart too, or a sub-app session (e.g. a second JSESSIONID)
    /// silently replaces the portal session.
    #[test]
    fn keeps_same_name_cookies_with_different_scopes_apart() {
        let records = vec![
            CookieRecord {
                domain: "smartcourse.hust.edu.cn".to_string(),
                include_subdomains: false,
                path: "/".to_string(),
                secure: false,
                expires: 0,
                name: "JSESSIONID".to_string(),
                value: "portal".to_string(),
            },
            CookieRecord {
                domain: ".smartcourse.hust.edu.cn".to_string(),
                include_subdomains: true,
                path: "/".to_string(),
                secure: false,
                expires: 0,
                name: "JSESSIONID".to_string(),
                value: "fanya".to_string(),
            },
        ];
        let jar = jar_from_records(records).unwrap();

        let url = Url::parse("https://smartcourse.hust.edu.cn/fyportal-smartcourse/x").unwrap();
        let header = jar.cookie_header_for(&url).unwrap();
        assert!(
            header.contains("JSESSIONID=portal") && header.contains("JSESSIONID=fanya"),
            "both scoped cookies must be sent, got: {header}"
        );
    }

    /// The startup restore client is built from these records. Exam-engine
    /// sessions on separate hosts must not overwrite one another even when
    /// both use the `JSESSIONID` name.
    #[test]
    fn restored_exam_engine_cookies_stay_on_their_hosts() {
        let jar = jar_from_records(vec![
            CookieRecord {
                domain: "studentexam-api.zhihuishu.com".into(),
                include_subdomains: false,
                path: "/".into(),
                secure: true,
                expires: 0,
                name: "JSESSIONID".into(),
                value: "student-engine".into(),
            },
            CookieRecord {
                domain: "taurusexam-api.zhihuishu.com".into(),
                include_subdomains: false,
                path: "/".into(),
                secure: true,
                expires: 0,
                name: "JSESSIONID".into(),
                value: "taurus-engine".into(),
            },
        ])
        .unwrap();

        let student = Url::parse("https://studentexam-api.zhihuishu.com/exam/list").unwrap();
        let taurus = Url::parse("https://taurusexam-api.zhihuishu.com/exam/list").unwrap();
        assert_eq!(
            jar.cookie_header_for(&student).as_deref(),
            Some("JSESSIONID=student-engine")
        );
        assert_eq!(
            jar.cookie_header_for(&taurus).as_deref(),
            Some("JSESSIONID=taurus-engine")
        );
    }

    /// A WKWebView capture reports the platform's same-name cookie pair with
    /// identical name, domain and path (the dot that would tell the scopes
    /// apart is dropped by the API). The store must still keep both.
    #[test]
    fn keeps_unscoped_duplicate_webview_cookies_apart() {
        let jar = jar_from_records(vec![
            CookieRecord {
                domain: "smartcourse.hust.edu.cn".into(),
                include_subdomains: false,
                path: "/".into(),
                secure: false,
                expires: 0,
                name: "JSESSIONID".into(),
                value: "portal".into(),
            },
            CookieRecord {
                domain: "smartcourse.hust.edu.cn".into(),
                include_subdomains: false,
                path: "/".into(),
                secure: false,
                expires: 0,
                name: "JSESSIONID".into(),
                value: "fanya".into(),
            },
        ])
        .unwrap();

        let url = Url::parse("https://smartcourse.hust.edu.cn/fyportal-smartcourse/x").unwrap();
        let header = jar.cookie_header_for(&url).unwrap();
        assert!(
            header.contains("JSESSIONID=portal") && header.contains("JSESSIONID=fanya"),
            "duplicate webview cookies must both be sent, got: {header}"
        );
    }

    #[test]
    fn path_scoped_cookies_match_only_their_paths() {
        let jar = ScopeAwareJar::from_records(vec![
            CookieRecord {
                domain: "smartcourse.hust.edu.cn".into(),
                include_subdomains: false,
                path: "/".into(),
                secure: false,
                expires: 0,
                name: "JSESSIONID".into(),
                value: "portal".into(),
            },
            CookieRecord {
                domain: "smartcourse.hust.edu.cn".into(),
                include_subdomains: false,
                path: "/fyportal-smartcourse".into(),
                secure: false,
                expires: 0,
                name: "JSESSIONID".into(),
                value: "fanya".into(),
            },
        ])
        .unwrap();

        let deep = Url::parse("https://smartcourse.hust.edu.cn/fyportal-smartcourse/a/b").unwrap();
        let header = jar.cookie_header_for(&deep).unwrap();
        assert_eq!(header, "JSESSIONID=fanya; JSESSIONID=portal");

        let root = Url::parse("https://smartcourse.hust.edu.cn/other").unwrap();
        let header = jar.cookie_header_for(&root).unwrap();
        assert_eq!(header, "JSESSIONID=portal");
    }

    #[test]
    fn set_cookies_replaces_only_the_same_identity() {
        let jar = jar_from_records(vec![
            CookieRecord {
                domain: "smartcourse.hust.edu.cn".into(),
                include_subdomains: false,
                path: "/".into(),
                secure: false,
                expires: 0,
                name: "route".into(),
                value: "old".into(),
            },
            CookieRecord {
                domain: ".smartcourse.hust.edu.cn".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: false,
                expires: 0,
                name: "route".into(),
                value: "domain-old".into(),
            },
        ])
        .unwrap();

        let url = Url::parse("https://smartcourse.hust.edu.cn/work/do").unwrap();
        let update = reqwest::header::HeaderValue::from_str(
            "route=domain-new; Path=/; Domain=smartcourse.hust.edu.cn",
        )
        .unwrap();
        reqwest::cookie::CookieStore::set_cookies(&*jar, &mut std::iter::once(&update), &url);

        let header = jar.cookie_header_for(&url).unwrap();
        assert!(
            header.contains("route=domain-new") && header.contains("route=old"),
            "only the domain cookie should be replaced, got: {header}"
        );
    }

    #[test]
    fn set_cookies_max_age_overrides_expires() {
        let jar = ScopeAwareJar::default();
        let url = Url::parse("https://smartcourse.hust.edu.cn/work").unwrap();
        let update = reqwest::header::HeaderValue::from_str(
            "session=alive; Path=/; Max-Age=3600; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        )
        .unwrap();
        let long_lived = reqwest::header::HeaderValue::from_str(
            "long-lived=alive; Path=/; Max-Age=9223372036854775807; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
        )
        .unwrap();
        let mut updates = [&update, &long_lived].into_iter();

        reqwest::cookie::CookieStore::set_cookies(&jar, &mut updates, &url);

        let header = jar.cookie_header_for(&url).unwrap();
        assert!(header.contains("session=alive"));
        assert!(header.contains("long-lived=alive"));
    }

    /// The review's second case: a `Max-Age` with no `Expires` at all must
    /// still be honored — a positive age stores a timed cookie, a zero age
    /// deletes the stored identity rather than leaving a session cookie.
    #[test]
    fn max_age_alone_without_expires_is_honored() {
        let url = Url::parse("https://smartcourse.hust.edu.cn/work").unwrap();
        let jar = jar_from_records(vec![CookieRecord {
            domain: "smartcourse.hust.edu.cn".into(),
            include_subdomains: false,
            path: "/".into(),
            secure: false,
            expires: 0,
            name: "session".into(),
            value: "old".into(),
        }])
        .unwrap();

        let timed =
            reqwest::header::HeaderValue::from_str("timed=alive; Path=/; Max-Age=3600").unwrap();
        reqwest::cookie::CookieStore::set_cookies(&*jar, &mut std::iter::once(&timed), &url);
        assert!(jar.cookie_header_for(&url).unwrap().contains("timed=alive"));

        let delete =
            reqwest::header::HeaderValue::from_str("session=gone; Path=/; Max-Age=0").unwrap();
        reqwest::cookie::CookieStore::set_cookies(&*jar, &mut std::iter::once(&delete), &url);
        let header = jar.cookie_header_for(&url).unwrap();
        assert!(
            !header.contains("session="),
            "Max-Age=0 must delete: {header}"
        );
        assert!(header.contains("timed=alive"));
    }

    #[test]
    fn nonpositive_max_age_deletes_only_the_matching_identity() {
        let jar = jar_from_records(vec![
            CookieRecord {
                domain: "smartcourse.hust.edu.cn".into(),
                include_subdomains: false,
                path: "/".into(),
                secure: false,
                expires: 0,
                name: "route".into(),
                value: "host-only".into(),
            },
            CookieRecord {
                domain: ".smartcourse.hust.edu.cn".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: false,
                expires: 0,
                name: "route".into(),
                value: "domain-root".into(),
            },
            CookieRecord {
                domain: ".smartcourse.hust.edu.cn".into(),
                include_subdomains: true,
                path: "/work".into(),
                secure: false,
                expires: 0,
                name: "route".into(),
                value: "domain-work".into(),
            },
        ])
        .unwrap();
        let url = Url::parse("https://smartcourse.hust.edu.cn/work/page").unwrap();
        let remove_domain_root = reqwest::header::HeaderValue::from_str(
            "route=gone; Domain=smartcourse.hust.edu.cn; Path=/; Max-Age=0; Expires=Thu, 01 Jan 2099 00:00:00 GMT",
        )
        .unwrap();
        reqwest::cookie::CookieStore::set_cookies(
            &*jar,
            &mut std::iter::once(&remove_domain_root),
            &url,
        );

        let header = jar.cookie_header_for(&url).unwrap();
        assert!(header.contains("route=host-only"));
        assert!(header.contains("route=domain-work"));
        assert!(!header.contains("route=domain-root"));

        let remove_domain_work = reqwest::header::HeaderValue::from_str(
            "route=gone; Domain=smartcourse.hust.edu.cn; Path=/work; Max-Age=-1; Expires=Thu, 01 Jan 2099 00:00:00 GMT",
        )
        .unwrap();
        reqwest::cookie::CookieStore::set_cookies(
            &*jar,
            &mut std::iter::once(&remove_domain_work),
            &url,
        );

        assert_eq!(
            jar.cookie_header_for(&url).as_deref(),
            Some("route=host-only")
        );
    }

    #[test]
    fn absent_or_malformed_max_age_falls_back_to_expires() {
        let jar = ScopeAwareJar::default();
        let url = Url::parse("https://smartcourse.hust.edu.cn/work").unwrap();
        // Distinct names: same-name cookies of one scope replace each other,
        // so each fallback case needs its own identity to stay observable.
        let updates = [
            reqwest::header::HeaderValue::from_str(
                "no-max-age=kept; Path=/; Expires=Thu, 01 Jan 2099 00:00:00 GMT",
            )
            .unwrap(),
            reqwest::header::HeaderValue::from_str(
                "bad-max-age=kept; Path=/; Max-Age=soon; Expires=Thu, 01 Jan 2099 00:00:00 GMT",
            )
            .unwrap(),
            reqwest::header::HeaderValue::from_str(
                "bad-max-age-expired=gone; Path=/; Max-Age=soon; Expires=Thu, 01 Jan 1970 00:00:00 GMT",
            )
            .unwrap(),
        ];

        reqwest::cookie::CookieStore::set_cookies(&jar, &mut updates.iter(), &url);

        let header = jar.cookie_header_for(&url).unwrap();
        assert!(header.contains("no-max-age=kept"));
        assert!(header.contains("bad-max-age=kept"));
        assert!(!header.contains("bad-max-age-expired"));
    }
}
