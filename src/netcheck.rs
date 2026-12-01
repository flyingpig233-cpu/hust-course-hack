//! Environment checks for the embedded login webview.
//!
//! The login window is rendered by the OS browser stack, which honours the
//! *system* proxy settings, while this crate's HTTP clients connect directly.
//! A proxy that is configured but not running therefore leaves every command
//! working while the login page cannot load at all (WebKit reports
//! `NSURLErrorDomain -1004` and the window stays blank). The desktop shell
//! runs [`login_network_problem`] before it opens the login window.

use std::{
    io,
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};
use url::Url;

/// How long to wait for a connection to a configured proxy.
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);

/// Port of a proxy that was configured without one.
#[cfg(any(target_os = "windows", test))]
const DEFAULT_PROXY_PORT: u16 = 80;

#[cfg(target_os = "windows")]
const INTERNET_SETTINGS_KEY: &str =
    "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";

/// One proxy server the browser stack would use.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProxyServer {
    /// Protocol the server is configured for (`http`, `https`, `socks`);
    /// `None` when a single server applies to every protocol.
    scheme: Option<&'static str>,
    host: String,
    port: u16,
}

impl ProxyServer {
    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    fn new(host: &str, port: u16, scheme: Option<&'static str>) -> Self {
        Self {
            scheme,
            host: host.trim().to_string(),
            port,
        }
    }

    /// Parse a `host[:port]` proxy specification.
    #[cfg(any(target_os = "windows", test))]
    fn parse(spec: &str, scheme: Option<&'static str>) -> Option<Self> {
        let spec = spec.trim();
        let (host, port) = if let Some(bracketed) = spec.strip_prefix('[') {
            // IPv6 literal, written as `[::1]:7892`.
            let (host, rest) = bracketed.split_once(']')?;
            (
                host,
                rest.strip_prefix(':').and_then(|port| port.parse().ok())?,
            )
        } else {
            match spec.rsplit_once(':') {
                // `host:port`; a second colon means a bare IPv6 literal.
                Some((host, port)) if !host.contains(':') => (host, port.parse().ok()?),
                _ => (spec, DEFAULT_PROXY_PORT),
            }
        };
        (!host.is_empty()).then(|| Self::new(host, port, scheme))
    }
}

/// The proxy settings the OS browser stack applies.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SystemProxy {
    servers: Vec<ProxyServer>,
    /// Host patterns that bypass every proxy.
    bypass: Vec<String>,
    /// An automatic configuration (PAC/WPAD) script decides per request.
    auto_config: bool,
}

impl SystemProxy {
    /// The servers a request to `url` would go through.
    ///
    /// Protocol-specific servers win; a single protocol-less server serves
    /// every protocol; a SOCKS server is the fallback for protocols without
    /// their own proxy.
    fn servers_for(&self, url: &Url) -> Vec<ProxyServer> {
        if self.auto_config {
            return Vec::new();
        }
        let Some(host) = url.host_str() else {
            return Vec::new();
        };
        if might_bypass(host, &self.bypass) {
            return Vec::new();
        }
        let scheme = url.scheme();
        let specific: Vec<_> = self
            .servers
            .iter()
            .filter(|server| server.scheme.is_some_and(|configured| configured == scheme))
            .collect();
        let any: Vec<_> = self
            .servers
            .iter()
            .filter(|server| server.scheme.is_none())
            .collect();
        let group = match (specific.is_empty(), any.is_empty()) {
            (false, _) => specific,
            (true, false) => any,
            (true, true) => self
                .servers
                .iter()
                .filter(|server| server.scheme == Some("socks"))
                .collect(),
        };
        group.into_iter().cloned().collect()
    }

    /// The first server a request to `url` needs that `connect` cannot reach.
    fn first_dead_server(
        &self,
        url: &Url,
        mut connect: impl FnMut(&str, u16) -> io::Result<()>,
    ) -> Option<ProxyServer> {
        self.servers_for(url)
            .into_iter()
            .find(|server| connect(&server.host, server.port).is_err())
    }
}

/// Parse the output of `scutil --proxy` (macOS).
#[cfg(any(target_os = "macos", test))]
fn parse_scutil_proxy(output: &str) -> SystemProxy {
    let mut proxy = SystemProxy::default();
    let mut values: Vec<(&str, &str)> = Vec::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('<') || line == "}" {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim().trim_end_matches('}').trim());
        if key.parse::<usize>().is_ok() {
            // Array member: the exception list. One member may hold several
            // comma-separated patterns.
            proxy
                .bypass
                .extend(value.split(',').map(|pattern| pattern.trim().to_string()));
        } else if !value.is_empty() {
            values.push((key, value));
        }
    }
    let value = |name: &str| {
        values
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| *value)
    };
    for (enable_key, host_key, port_key, scheme) in [
        ("HTTPEnable", "HTTPProxy", "HTTPPort", "http"),
        ("HTTPSEnable", "HTTPSProxy", "HTTPSPort", "https"),
        ("SOCKSEnable", "SOCKSProxy", "SOCKSPort", "socks"),
    ] {
        if value(enable_key) != Some("1") {
            continue;
        }
        let (Some(host), Some(Ok(port))) =
            (value(host_key), value(port_key).map(str::parse::<u16>))
        else {
            continue;
        };
        proxy
            .servers
            .push(ProxyServer::new(host, port, Some(scheme)));
    }
    proxy.auto_config = value("ProxyAutoConfigEnable") == Some("1")
        || value("ProxyAutoDiscoveryEnable") == Some("1");
    proxy
}

/// Parse the output of `reg query` for the Internet Settings key (Windows).
#[cfg(any(target_os = "windows", test))]
fn parse_windows_proxy(output: &str) -> SystemProxy {
    let mut proxy = SystemProxy::default();
    let mut enabled = false;
    let mut server_spec = None;
    for line in output.lines() {
        let line = line.trim();
        let mut fields = line.split_whitespace();
        let (Some(name), Some(kind)) = (fields.next(), fields.next()) else {
            continue;
        };
        // `REG_SZ` values may contain spaces: take everything after the type.
        let Some(value) = line
            .split_once(kind)
            .map(|(_, rest)| rest.trim())
            .filter(|rest| !rest.is_empty())
        else {
            continue;
        };
        match (name, kind, value) {
            ("ProxyEnable", "REG_DWORD", "0x1") => enabled = true,
            ("ProxyServer", "REG_SZ", _) => server_spec = Some(value.to_string()),
            ("ProxyOverride", "REG_SZ", _) => proxy.bypass.extend(
                value
                    .split(';')
                    .map(|pattern| pattern.trim())
                    .filter(|pattern| !pattern.is_empty())
                    .map(str::to_string),
            ),
            ("AutoConfigURL", "REG_SZ", _) => proxy.auto_config = true,
            _ => {}
        }
    }
    if !enabled {
        return proxy;
    }
    let Some(spec) = server_spec else {
        return proxy;
    };
    for part in spec.split(';') {
        match part.trim().split_once('=') {
            Some((protocol, server)) => {
                let scheme = match protocol.trim().to_ascii_lowercase().as_str() {
                    "http" => Some("http"),
                    "https" => Some("https"),
                    "socks" => Some("socks"),
                    _ => continue,
                };
                if let Some(server) = ProxyServer::parse(server, scheme) {
                    proxy.servers.push(server);
                }
            }
            None => {
                if let Some(server) = ProxyServer::parse(part, None) {
                    proxy.servers.push(server);
                }
            }
        }
    }
    proxy
}

/// Whether a bypass pattern could keep `host` off the proxy. Deliberately
/// over-matches: a false match only skips the check, while a missed match
/// would report a proxy the request never uses.
fn might_bypass(host: &str, patterns: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    patterns.iter().any(|raw| {
        let pattern = raw.trim().to_ascii_lowercase();
        if pattern.is_empty() {
            return false;
        }
        // Windows: hostnames without a dot.
        if pattern == "<local>" {
            return !host.contains('.');
        }
        let pattern = pattern
            .strip_prefix("https://")
            .or_else(|| pattern.strip_prefix("http://"))
            .unwrap_or(&pattern);
        let pattern = pattern.split(':').next().unwrap_or(pattern);
        match pattern.split_once('*') {
            // `*example.com` is a suffix match; `10.*` and `172.2*` are
            // address prefixes.
            Some((prefix, suffix)) => {
                host.starts_with(prefix.trim_start_matches('.'))
                    && host.ends_with(suffix.trim_start_matches('.'))
            }
            None => host == pattern || host.ends_with(&format!(".{pattern}")),
        }
    })
}

fn tcp_connect(host: &str, port: u16, timeout: Duration) -> io::Result<()> {
    let mut last = io::Error::other("proxy address did not resolve");
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(_) => return Ok(()),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Whether `host:port` accepts a TCP connection within `timeout`.
pub fn can_connect(host: &str, port: u16, timeout: Duration) -> bool {
    tcp_connect(host, port, timeout).is_ok()
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn capture(program: &str, args: &[&str]) -> io::Result<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{program} exited with {}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The proxy settings the OS browser stack uses.
pub fn system_proxy() -> io::Result<SystemProxy> {
    #[cfg(target_os = "macos")]
    {
        Ok(parse_scutil_proxy(&capture(
            "/usr/bin/scutil",
            &["--proxy"],
        )?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(parse_windows_proxy(&capture(
            "reg",
            &["query", INTERNET_SETTINGS_KEY],
        )?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Ok(SystemProxy::default())
    }
}

fn dead_proxy_message(server: &ProxyServer) -> String {
    let address = format!("{}:{}", server.host, server.port);
    #[cfg(target_os = "macos")]
    let settings = "「系统设置 → 网络 → 代理」";
    #[cfg(target_os = "windows")]
    let settings = "「设置 → 网络和 Internet → 代理」";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let settings = "系统网络设置";
    format!(
        "系统代理 {address} 当前无法连接，平台页面加载不出来。请先启动你的代理/VPN 软件，\
         或在{settings}里关闭代理，然后再试。"
    )
}

/// Why the login page at `entry` cannot load, when a system proxy the page
/// goes through is not running. `None` when no proxy blocks the page (or the
/// settings could not be read).
pub fn login_network_problem(entry: &str) -> Option<String> {
    let url = Url::parse(entry).ok()?;
    let proxy = system_proxy().ok()?;
    proxy
        .first_dead_server(&url, |host, port| {
            tcp_connect(host, port, PROXY_CONNECT_TIMEOUT)
        })
        .map(|server| dead_proxy_message(&server))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCUTIL_LIVE: &str = "\
<dictionary> {
  ExceptionsList : <array> {
    0 : *zhihu.com,*zhimg.com,localhost,*.local,127.*,10.*,172.2*
  }
  FTPPassive : 1
  HTTPEnable : 1
  HTTPPort : 7892
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7892
  HTTPSProxy : 127.0.0.1
  ProxyAutoConfigEnable : 0
  SOCKSEnable : 1
  SOCKSPort : 7892
  SOCKSProxy : 127.0.0.1
}
";

    const REG_LIVE: &str = "\
HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings
    ProxyEnable    REG_DWORD    0x1
    ProxyServer    REG_SZ    127.0.0.1:7892
    ProxyOverride    REG_SZ    localhost;127.*;10.*;172.16.*;192.168.*;<local>
    AutoConfigURL    REG_SZ

";

    fn url(value: &str) -> Url {
        Url::parse(value).expect("test URL")
    }

    fn server(scheme: Option<&'static str>, host: &str, port: u16) -> ProxyServer {
        ProxyServer::new(host, port, scheme)
    }

    fn dead(_: &str, _: u16) -> io::Result<()> {
        Err(io::Error::other("connection refused"))
    }

    fn alive(_: &str, _: u16) -> io::Result<()> {
        Ok(())
    }

    #[test]
    fn parses_proxy_specs() {
        assert_eq!(
            ProxyServer::parse("127.0.0.1:7892", None),
            Some(server(None, "127.0.0.1", 7892))
        );
        assert_eq!(
            ProxyServer::parse("[::1]:7890", Some("http")),
            Some(server(Some("http"), "::1", 7890))
        );
        // A server without a port uses the default port; bare IPv6 stays whole.
        assert_eq!(
            ProxyServer::parse("proxy.example", None),
            Some(server(None, "proxy.example", 80))
        );
        assert_eq!(
            ProxyServer::parse("::1", None),
            Some(server(None, "::1", 80))
        );
        assert_eq!(ProxyServer::parse(":7892", None), None);
        assert_eq!(ProxyServer::parse("127.0.0.1:notaport", None), None);
    }

    #[test]
    fn parses_scutil_output() {
        let proxy = parse_scutil_proxy(SCUTIL_LIVE);
        assert!(!proxy.auto_config);
        assert_eq!(
            proxy.servers,
            vec![
                server(Some("http"), "127.0.0.1", 7892),
                server(Some("https"), "127.0.0.1", 7892),
                server(Some("socks"), "127.0.0.1", 7892),
            ]
        );
        assert_eq!(
            proxy.bypass,
            vec![
                "*zhihu.com",
                "*zhimg.com",
                "localhost",
                "*.local",
                "127.*",
                "10.*",
                "172.2*",
            ]
        );
    }

    #[test]
    fn scutil_without_proxies_is_empty() {
        let proxy = parse_scutil_proxy(
            "<dictionary> {\n  HTTPEnable : 0\n  HTTPSEnable : 0\n  ProxyAutoConfigEnable : 0\n}\n",
        );
        assert_eq!(proxy, SystemProxy::default());
    }

    #[test]
    fn scutil_keeps_incomplete_servers_out() {
        // Enabled without a port: the webview cannot use it either way, so
        // there is nothing to check.
        let proxy = parse_scutil_proxy("HTTPEnable : 1\nHTTPProxy : 127.0.0.1\n");
        assert!(proxy.servers.is_empty());
    }

    #[test]
    fn parses_windows_output() {
        let proxy = parse_windows_proxy(REG_LIVE);
        assert!(!proxy.auto_config);
        assert_eq!(proxy.servers, vec![server(None, "127.0.0.1", 7892)]);
        assert_eq!(proxy.bypass[0], "localhost");
        assert_eq!(proxy.bypass.last().map(String::as_str), Some("<local>"));
    }

    #[test]
    fn windows_per_protocol_servers_only_serve_their_protocol() {
        let proxy = parse_windows_proxy(
            "ProxyEnable    REG_DWORD    0x1\n    ProxyServer    REG_SZ    http=10.0.0.2:8080;\
             https=10.0.0.3:8443;ftp=10.0.0.4;socks=10.0.0.5:1080\n",
        );
        assert_eq!(
            proxy.servers,
            vec![
                server(Some("http"), "10.0.0.2", 8080),
                server(Some("https"), "10.0.0.3", 8443),
                server(Some("socks"), "10.0.0.5", 1080),
            ]
        );
        assert_eq!(
            proxy.servers_for(&url("https://onlineweb.zhihuishu.com/")),
            vec![server(Some("https"), "10.0.0.3", 8443)]
        );
        // Protocols without a server of their own fall back to SOCKS.
        for entry in ["ws://example.com/socket", "ftp://example.com/"] {
            assert_eq!(
                proxy.servers_for(&url(entry)),
                vec![server(Some("socks"), "10.0.0.5", 1080)],
                "{entry}"
            );
        }
    }

    #[test]
    fn windows_disabled_or_pac_proxies_are_not_checked() {
        let disabled = parse_windows_proxy(
            "ProxyEnable    REG_DWORD    0x0\nProxyServer    REG_SZ    127.0.0.1:7892\n",
        );
        assert_eq!(disabled, SystemProxy::default());
        let pac = parse_windows_proxy(
            "AutoConfigURL    REG_SZ    http://proxy/wpad.dat\nProxyEnable    REG_DWORD    0x1\nProxyServer    REG_SZ    127.0.0.1:7892\n",
        );
        assert!(pac.auto_config);
        assert!(
            pac.first_dead_server(&url("https://example.com/"), dead)
                .is_none()
        );
    }

    #[test]
    fn reports_a_dead_proxy_the_page_goes_through() {
        let proxy = parse_scutil_proxy(SCUTIL_LIVE);
        let entry = url("https://umooc.ulearning.cn/pc.html");
        assert_eq!(
            proxy.first_dead_server(&entry, dead),
            Some(server(Some("https"), "127.0.0.1", 7892))
        );
        assert!(proxy.first_dead_server(&entry, alive).is_none());
    }

    #[test]
    fn skips_proxies_the_host_bypasses() {
        let proxy = parse_scutil_proxy(SCUTIL_LIVE);
        for entry in [
            "https://zhihu.com/",
            "https://www.zhihu.com/",
            "http://localhost:1420/",
            "http://printer.local/",
            "http://127.0.0.1:7892/",
            "http://10.1.2.3/",
            "http://172.20.1.1/",
        ] {
            assert!(
                proxy.first_dead_server(&url(entry), dead).is_none(),
                "{entry} must bypass the proxy"
            );
        }
        // A suffix is not a substring.
        assert!(
            proxy
                .first_dead_server(&url("https://www.zhihuishu.com/"), dead)
                .is_some()
        );
    }

    #[test]
    fn platform_login_entries_are_not_bypassed() {
        let proxy = parse_windows_proxy(REG_LIVE);
        for entry in [
            "https://smartcourse.hust.edu.cn/",
            "https://onlineweb.zhihuishu.com/onlinestuh5",
            "https://umooc.ulearning.cn/pc.html",
        ] {
            assert!(proxy.first_dead_server(&url(entry), dead).is_some());
        }
    }

    #[test]
    fn dead_proxy_message_names_the_proxy() {
        let message = dead_proxy_message(&server(Some("https"), "127.0.0.1", 7892));
        assert!(message.contains("127.0.0.1:7892"), "{message}");
        assert!(!message.contains('{'), "{message}");
    }

    #[test]
    fn can_connect_distinguishes_open_and_closed_ports() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        assert!(can_connect("127.0.0.1", port, Duration::from_secs(2)));
        // Releasing the only listener leaves a port nothing answers on.
        drop(listener);
        assert!(!can_connect("127.0.0.1", port, Duration::from_secs(2)));
    }
}
