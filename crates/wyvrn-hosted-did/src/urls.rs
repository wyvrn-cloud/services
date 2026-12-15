//! Where a DID's files are.

/// A `did:web` or `did:webvh`, taken apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// For a `did:webvh`, the hash its log has to match.
    pub scid: Option<String>,
    /// The host, with its port if it names one: `id.example`, `id.example:8443`.
    pub host: String,
    /// The path segments after the host: `["alice"]`, `["official", "news"]`.
    pub path: Vec<String>,
}

impl Location {
    pub fn of(did: &str) -> Option<Self> {
        let (scid, rest) = if let Some(rest) = did.strip_prefix("did:webvh:") {
            let (scid, rest) = rest.split_once(':')?;
            (Some(scid.to_string()), rest)
        } else {
            (None, did.strip_prefix("did:web:")?)
        };
        // Nothing of a DID URL's: no path, query or fragment.
        if rest.is_empty() || rest.contains(['/', '?', '#']) {
            return None;
        }
        let mut parts = rest.split(':');
        // A port is written `%3A` in the host, since `:` separates the parts.
        let host = parts.next()?.replace("%3A", ":").replace("%3a", ":");
        if !host_allowed(&host) {
            return None;
        }
        let path: Vec<String> = parts.map(str::to_string).collect();
        path.iter().all(|segment| segment_allowed(segment)).then_some(Self { scid, host, path })
    }

    /// Whether another DID is at the same host and path: a `did:web` and the
    /// `did:webvh` it is the shadow of.
    pub fn same_place(&self, other: &Self) -> bool {
        self.host == other.host && self.path == other.path
    }

    fn base(&self) -> String {
        let mut url = format!("https://{}", self.host);
        for segment in &self.path {
            url.push('/');
            url.push_str(segment);
        }
        url
    }

    /// `did.json`: under `.well-known` for a DID that is only a host.
    pub fn web_document(&self) -> String {
        if self.path.is_empty() {
            format!("https://{}/.well-known/did.json", self.host)
        } else {
            format!("{}/did.json", self.base())
        }
    }

    /// `did.jsonl`: under `.well-known` for a DID that is only a host.
    pub fn log(&self) -> String {
        if self.path.is_empty() {
            format!("https://{}/.well-known/did.jsonl", self.host)
        } else {
            format!("{}/did.jsonl", self.base())
        }
    }

    /// `did-witness.json`, beside the log: the witnesses' proofs, for a log that
    /// names witnesses.
    pub fn witness(&self) -> String {
        if self.path.is_empty() {
            format!("https://{}/.well-known/did-witness.json", self.host)
        } else {
            format!("{}/did-witness.json", self.base())
        }
    }

    /// `whois.vp`: beside the log, and never under `.well-known`.
    pub fn whois(&self) -> String {
        format!("{}/whois.vp", self.base())
    }

    /// `https://host`, to tell whether another URL is the same origin.
    pub fn origin(&self) -> String {
        format!("https://{}", self.host)
    }
}

/// Whether `host` (its port, if any, decoded) is a domain name as did:web has it:
/// dot-separated labels of letters, digits and `-` (RFC 1035, 1123), never an IP
/// address, then perhaps `:` and a port. Anything else (`@`, `\`, `%`, a space)
/// could make the address it is fetched from another host than it reads as:
/// `id.example@evil.example` went to evil.example (security review 2026-12, HOST-7).
fn host_allowed(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    if port.is_some_and(|port| port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err()) {
        return false;
    }
    let label = |label: &str| !label.is_empty() && label.len() <= 63 && !label.starts_with('-') && !label.ends_with('-') && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    // "It MUST NOT include IP addresses" (did:web): a dotted IPv4 address is
    // labels of digits; an IPv6 one has brackets and colons, already refused.
    !name.is_empty() && name.len() <= 253 && name.split('.').all(label) && name.parse::<std::net::Ipv4Addr>().is_err()
}

/// Whether a path segment can only be read as one: nothing empty, no `.` or
/// `..` (which would go up a level), and no space, `\` or control character.
fn segment_allowed(segment: &str) -> bool {
    !segment.is_empty() && segment != "." && segment != ".." && !segment.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_did_says_where_its_files_are() {
        let alice = Location::of("did:webvh:QmScid:id.example:alice").unwrap();
        assert_eq!(alice.scid.as_deref(), Some("QmScid"));
        assert_eq!(alice.log(), "https://id.example/alice/did.jsonl");
        assert_eq!(alice.whois(), "https://id.example/alice/whois.vp");
        assert_eq!(alice.witness(), "https://id.example/alice/did-witness.json");
        let web = Location::of("did:web:id.example:alice").unwrap();
        assert_eq!(web.web_document(), "https://id.example/alice/did.json");
        assert!(web.same_place(&alice));
        assert!(!web.same_place(&Location::of("did:web:id.example:alicia").unwrap()));
        assert!(!web.same_place(&Location::of("did:web:other.example:alice").unwrap()));

        let news = Location::of("did:web:id.example%3A8443:official:news").unwrap();
        assert_eq!(news.web_document(), "https://id.example:8443/official/news/did.json");

        let root = Location::of("did:web:example.com").unwrap();
        assert_eq!(root.web_document(), "https://example.com/.well-known/did.json");
        assert_eq!(Location::of("did:webvh:QmScid:example.com").unwrap().log(), "https://example.com/.well-known/did.jsonl");
        assert_eq!(root.whois(), "https://example.com/whois.vp");
        assert_eq!(Location::of("did:web:localhost%3A8081:news").unwrap().host, "localhost:8081");
        assert_eq!(Location::of("did:web:my-host.example:a@b").unwrap().path, vec!["a@b"]);
    }

    #[test]
    fn what_is_not_a_web_did_has_no_place() {
        for not in ["did:peer:4zQm", "did:web:", "did:webvh:QmScid", "did:web:a.example:", "did:web:a.example::b", "did:web:a.example/x", "did:web:a.example#key", "did:web:a.example?x=1"] {
            assert!(Location::of(not).is_none(), "{not}");
        }
        // A host is a domain name, and nothing that could send a fetch elsewhere (HOST-7).
        for not in [
            "did:web:id.wyvrn.app@evil.example:user:bob",
            "did:webvh:QmScid:id.example%40evil.example:alice",
            "did:web:id.example\\evil.example",
            "did:web:id.example%2Fevil",
            "did:web:id example",
            "did:web:-id.example",
            "did:web:id..example",
            "did:web:127.0.0.1",
            "did:web:10.0.0.5%3A8443:a",
            "did:web:%5B%3A%3A1%5D",
            "did:web:id.example%3A",
            "did:web:id.example%3A99999",
            "did:web:id.example%3Aabc",
            "did:web:id.example:..:x",
            "did:web:id.example:a%20b:c d",
        ] {
            assert!(Location::of(not).is_none(), "{not}");
        }
    }
}
