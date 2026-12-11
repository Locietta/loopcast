//! Meet server addresses and invite links, shared by the join screen and
//! Settings so both accept and normalize exactly the same input.
//!
//! A Meet address is `http(s)://host[:port][/prefix]`; an invite link is that
//! plus `/rooms/<room>` (and maybe a query). The scheme may be omitted
//! (`https://` is assumed) and is case-insensitive.

use gpui_kit::http_client::Url;

/// Parses `raw` as an http(s) URL; `https://` is assumed without a scheme.
/// Rejects user info and anything whose host is missing.
fn parse(raw: &str) -> Option<Url> {
    let s = raw.trim();
    if s.is_empty() || s.contains(char::is_whitespace) || s.contains('\\') || s.starts_with('/') {
        return None;
    }
    let address = match s.split_once("://") {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") => {
            s.to_string()
        }
        Some(_) => return None,
        None => format!("https://{s}"),
    };
    // `Url` forgives things a typo would produce (`https:///host`, `host:`).
    let authority = address
        .split_once("://")?
        .1
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.is_empty() || authority.starts_with(':') || authority.ends_with(':') || authority.contains('@') {
        return None;
    }
    let url = Url::parse(&address).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

/// The non-empty path segments.
fn segments(url: &Url) -> Vec<&str> {
    url.path_segments()
        .map(|s| s.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default()
}

/// `scheme://host[:port]` plus the path segments before `/rooms` (if any).
fn base(url: &Url, segments: &[&str]) -> String {
    let prefix: Vec<&str> = segments.iter().copied().take_while(|s| *s != "rooms").collect();
    let mut out = url.origin().ascii_serialization();
    for s in prefix {
        out.push('/');
        out.push_str(s);
    }
    out
}

/// Normalizes a Meet address: adds `https://` when no scheme is given,
/// lowercases scheme and host, drops a trailing `/`, and cuts an invite
/// link back to its server (`…/rooms/x` → `…`). `None` if it is not a
/// usable address (also with a query or fragment).
pub fn normalize(raw: &str) -> Option<String> {
    let url = parse(raw)?;
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    Some(base(&url, &segments(&url)))
}

/// `https://host[/prefix]/rooms/<room>[?…]` (scheme optional) → the Meet
/// address and the percent-decoded room name.
pub fn parse_invite(text: &str) -> Option<(String, String)> {
    let url = parse(text)?;
    let segments = segments(&url);
    let at = segments.iter().position(|s| *s == "rooms")?;
    let room = percent_decode(segments.get(at + 1)?);
    let room = room.trim();
    (!room.is_empty()).then(|| (base(&url, &segments), room.to_string()))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// Host part of a Meet address, for the compact server line.
pub fn host_of(url: &str) -> &str {
    let rest = url.split("://").nth(1).unwrap_or(url);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

#[cfg(test)]
mod tests {
    use super::{host_of, normalize, parse_invite, percent_decode};

    #[test]
    fn addresses() {
        let n = |s| normalize(s);
        assert_eq!(
            n("https://meet.example.com/").as_deref(),
            Some("https://meet.example.com")
        );
        assert_eq!(n("  meet.example.com ").as_deref(), Some("https://meet.example.com"));
        assert_eq!(n("http://10.0.0.1:3000").as_deref(), Some("http://10.0.0.1:3000"));
        assert_eq!(n("example.com/meet").as_deref(), Some("https://example.com/meet"));
        assert_eq!(
            n("http://localhost:7880/base/").as_deref(),
            Some("http://localhost:7880/base")
        );
        // Case-insensitive scheme, lowercased host, default port dropped.
        assert_eq!(
            n("HTTPS://Meet.Example.com:443").as_deref(),
            Some("https://meet.example.com")
        );
        // An invite link pasted as the server.
        assert_eq!(
            n("https://meet.example.com/rooms/friends").as_deref(),
            Some("https://meet.example.com")
        );
        assert_eq!(n("https://h/prefix/rooms/x").as_deref(), Some("https://h/prefix"));
        for invalid in [
            "",
            "a b",
            "bad host",
            "https://",
            "http://",
            "https:///path",
            "https:",
            "ftp://x",
            "user@host",
            "host:wrong",
            "host:",
            "/rooms/x",
            "https://h/?q=1",
            "https://h/#x",
        ] {
            assert_eq!(n(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn invite_links() {
        assert_eq!(
            parse_invite("https://meet.example.com/rooms/weekend"),
            Some(("https://meet.example.com".into(), "weekend".into()))
        );
        assert_eq!(
            parse_invite(" live.example.com/rooms/%E5%91%A8%E6%9C%AB?x=1 "),
            Some(("https://live.example.com".into(), "周末".into()))
        );
        assert_eq!(
            parse_invite("https://h/sub/rooms/a-b/"),
            Some(("https://h/sub".into(), "a-b".into()))
        );
        assert_eq!(
            parse_invite("HTTPS://H.example/rooms/x"),
            Some(("https://h.example".into(), "x".into()))
        );
        assert_eq!(parse_invite("https://h/rooms/"), None);
        assert_eq!(parse_invite("weekend"), None);
        assert_eq!(parse_invite("ftp://h/rooms/x"), None);
        assert_eq!(percent_decode("a%2"), "a%2");
        // Round trip with the link we hand out.
        let url = loopcast_core::room::invite_url("https://m.example", "周末 room");
        assert_eq!(
            parse_invite(&url),
            Some(("https://m.example".into(), "周末 room".into()))
        );
        // Whatever an invite yields is a valid address as is.
        let (meet, _) = parse_invite("Live.Example.com:8443/x/rooms/r").unwrap();
        assert_eq!(normalize(&meet).as_deref(), Some(meet.as_str()));
    }

    #[test]
    fn hosts() {
        assert_eq!(host_of("https://meet.example.com/base"), "meet.example.com");
        assert_eq!(host_of("http://10.0.0.1:3000"), "10.0.0.1:3000");
    }
}
