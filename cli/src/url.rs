/// The parts of a `ws://` URL that pairing checks: scheme, host, port, path, and whether it has anything else.
#[derive(Debug, Clone, PartialEq)]
pub struct Url {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
    pub path: String,
    pub has_user: bool,
    pub has_query: bool,
    pub has_fragment: bool,
}

impl Url {
    pub fn parse(text: &str) -> Option<Url> {
        let (scheme, rest) = text.split_once("://")?;
        if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) {
            return None;
        }
        let (rest, fragment) = match rest.split_once('#') { Some((a, _)) => (a, true), None => (rest, false) };
        let (rest, query) = match rest.split_once('?') { Some((a, _)) => (a, true), None => (rest, false) };
        let (authority, path) = match rest.find('/') { Some(at) => (&rest[..at], &rest[at..]), None => (rest, "") };
        let (has_user, hostport) = match authority.rsplit_once('@') { Some((_, h)) => (true, h), None => (false, authority) };
        let (host, port) = if let Some(inner) = hostport.strip_prefix('[') {
            let (host, after) = inner.split_once(']')?;
            let port = match after.strip_prefix(':') { Some(p) => Some(p.parse().ok()?), None if after.is_empty() => None, None => return None };
            (host.to_string(), port)
        } else {
            match hostport.rsplit_once(':') {
                Some((host, port)) => (host.to_string(), Some(port.parse().ok()?)),
                None => (hostport.to_string(), None),
            }
        };
        if host.is_empty() {
            return None;
        }
        Some(Url { scheme: scheme.to_lowercase(), host, port, path: path.to_string(), has_user, has_query: query, has_fragment: fragment })
    }

    /// `host:port` for a socket connection, with brackets around an IPv6 address.
    pub fn socket_address(&self) -> String {
        let port = self.port.unwrap_or(if self.scheme == "wss" { 443 } else { 80 });
        if self.host.contains(':') { format!("[{}]:{port}", self.host) } else { format!("{}:{port}", self.host) }
    }
}

#[cfg(test)]
mod tests {
    use super::Url;

    #[test]
    fn parses_websocket_endpoints() {
        let url = Url::parse("ws://192.168.1.4:6768").unwrap();
        assert_eq!((url.host.as_str(), url.port, url.path.as_str()), ("192.168.1.4", Some(6768), ""));
        let url = Url::parse("ws://[fe80::1]:80/x?y#z").unwrap();
        assert_eq!((url.host.as_str(), url.port, url.path.as_str(), url.has_query, url.has_fragment), ("fe80::1", Some(80), "/x", true, true));
        assert!(Url::parse("ws://user@host:1").unwrap().has_user);
        assert!(Url::parse("nonsense").is_none());
    }
}
