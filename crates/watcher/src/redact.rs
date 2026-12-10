//! Cutting URLs to their origin, for log lines and error texts.
//!
//! The path or query of an RPC URL often holds the provider's API key, the
//! path of a webhook URL its token, and a database URL the password.

use alloy::transports::http::reqwest::Url;

/// `text` with every URL in it cut to its origin (see [`url_origin`]). For the
/// text of a failed RPC call, which names the URL the request went to.
pub fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(separator) = rest.find("://") {
        // The scheme is the run of scheme characters right before "://".
        let scheme_start = rest[..separator]
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            .last()
            .map_or(separator, |(i, _)| i);
        // The URL goes on to the next space or double quote. Closing
        // punctuation at its end belongs to the sentence around it.
        let url_end = rest[separator..]
            .find(|c: char| c.is_whitespace() || c == '"')
            .map_or(rest.len(), |i| separator + i);
        let quoted = &rest[scheme_start..url_end];
        let url = quoted.trim_end_matches([')', '\'', ',', '.', ';', ':']);
        out.push_str(&rest[..scheme_start]);
        if scheme_start + url.len() == separator + "://".len() {
            // A scheme that is named, with nothing behind it.
            out.push_str(quoted);
        } else {
            out.push_str(&url_origin(url));
            out.push_str(&quoted[url.len()..]);
        }
        rest = &rest[url_end..];
    }
    out.push_str(rest);
    out
}

/// Scheme, host and port of a URL. The path, the query and any credentials
/// are left out. What is not a complete URL, or has a '@' behind the host, is
/// not shown at all.
pub fn url_origin(url: &str) -> String {
    origin(url).unwrap_or_else(|| "<URL not shown>".to_string())
}

fn origin(url: &str) -> Option<String> {
    let url = url.trim();
    let (scheme, after_scheme) = url.split_once("://")?;
    // The parser is lenient: it takes "http:host" for a URL, skips slashes in
    // front of the host, and drops tabs and line breaks. What it then takes
    // for the host can be a part of the credentials or the path.
    let is_scheme = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    if !scheme.chars().all(is_scheme)
        || after_scheme.starts_with(['/', '\\'])
        || url.contains(|c: char| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    // A '@' behind the host can mean that a '/', '?' or '#' in the credentials
    // was not encoded, and that what the parser takes for the host is a part
    // of them. (Looked for in the text as written: the parser takes '..' out
    // of a path.)
    let host_end = after_scheme.find(['/', '\\', '?', '#']);
    if host_end.is_some_and(|end| after_scheme[end..].contains('@')) {
        return None;
    }
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(port) => format!("{}://{}:{}", parsed.scheme(), host, port),
        None => format!("{}://{}", parsed.scheme(), host),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redact_urls_cuts_every_url_to_its_origin() {
        for (text, redacted) in [
            (
                "error sending request for url (http://127.0.0.1:8545/v2/SECRETKEY)",
                "error sending request for url (http://127.0.0.1:8545)",
            ),
            (
                "https://user:pw@rpc.example.com/v2/SECRETKEY: timed out",
                "https://rpc.example.com: timed out",
            ),
            (
                r#"{"url":"wss://rpc.example.com/ws/SECRETKEY","code":1}"#,
                r#"{"url":"wss://rpc.example.com","code":1}"#,
            ),
            (
                "first http://a.example.com/SECRETKEY, then http://b.example.com?k=SECRETKEY.",
                "first http://a.example.com, then http://b.example.com.",
            ),
            ("://SECRETKEY", "<URL not shown>"),
            (
                "http:///SECRETKEY, ws://\\\\SECRETKEY",
                "<URL not shown>, <URL not shown>",
            ),
            (
                "postgres://indexer:12#SECRET@db:5432/tee refused",
                "<URL not shown> refused",
            ),
            ("http://host/SECRETKEY://", "http://host"),
            (
                "HTTPS://RPC.example.com/SECRETKEY",
                "https://rpc.example.com",
            ),
            (
                "must start with http://, https://, ws://, or wss://.",
                "must start with http://, https://, ws://, or wss://.",
            ),
            ("missing '://' separator", "missing '://' separator"),
            ("no URL here", "no URL here"),
            ("", ""),
        ] {
            assert_eq!(redact_urls(text), redacted);
        }
    }

    #[test]
    fn test_url_origin_drops_path_query_and_credentials() {
        assert_eq!(
            url_origin("https://user:pw@arb-mainnet.example.com/v2/SECRETKEY?x=1"),
            "https://arb-mainnet.example.com"
        );
        assert_eq!(url_origin("http://127.0.0.1:8545"), "http://127.0.0.1:8545");
        assert_eq!(
            url_origin("postgres://indexer:SECRETPW@db.example.com:5432/tee"),
            "postgres://db.example.com:5432"
        );
        assert_eq!(
            url_origin("wss://rpc.example.com:8546/ws/SECRETKEY"),
            "wss://rpc.example.com:8546"
        );
        assert_eq!(url_origin("SECRETKEY, not a URL"), "<URL not shown>");
        assert_eq!(url_origin("file:///etc/SECRETKEY"), "<URL not shown>");
        // Spaces around it do not count.
        assert_eq!(
            url_origin(" https://rpc.example.com/SECRETKEY\n"),
            "https://rpc.example.com"
        );
        // Credentials with a character that should have been encoded, and
        // texts that the parser reads as a URL although they are not one.
        for url in [
            "https://user:p@ss#SECRET@host/",
            "https://user:1/SECRET@host/",
            "https://user:1?SECRET@host/",
            "https://SECRET:1/x@host/..",
            "https://SECRET:1/x@host/%2e%2e/a",
            "http:SECRET",
            "http:SECRET?u=http://z",
            "http:SECRET:1/x@h/?u=http://z",
            "https:\\\\SECRET:1/x@host/://",
            "https://\t/SECRET/x",
            "https://h\nSECRET/x",
        ] {
            assert_eq!(url_origin(url), "<URL not shown>", "{url}");
        }
    }

    // -- Property tests --

    mod properties {
        use super::*;
        use proptest::prelude::*;

        /// A URL with secrets in every part that is not the origin.
        #[derive(Debug, Clone)]
        struct SecretUrl {
            scheme: &'static str,
            host: String,
            port: Option<u16>,
            user: Option<(String, String)>,
            path: Option<String>,
            query: Option<String>,
            fragment: Option<String>,
        }

        impl SecretUrl {
            fn text(&self) -> String {
                let mut s = format!("{}://", self.scheme);
                if let Some((user, password)) = &self.user {
                    s.push_str(&format!("{user}:{password}@"));
                }
                s.push_str(&self.host);
                if let Some(port) = self.port {
                    s.push_str(&format!(":{port}"));
                }
                if let Some(path) = &self.path {
                    s.push_str(&format!("/v2/{path}"));
                }
                if let Some(query) = &self.query {
                    s.push_str(&format!("?key={query}"));
                }
                if let Some(fragment) = &self.fragment {
                    s.push_str(&format!("#{fragment}"));
                }
                s
            }

            fn secrets(&self) -> Vec<&str> {
                let mut out = Vec::new();
                if let Some((user, password)) = &self.user {
                    out.push(user.as_str());
                    out.push(password.as_str());
                }
                out.extend(self.path.as_deref());
                out.extend(self.query.as_deref());
                out.extend(self.fragment.as_deref());
                out
            }

            fn origin(&self) -> String {
                // The parser leaves out the scheme's default port.
                let default = match self.scheme {
                    "http" | "ws" => Some(80),
                    "https" | "wss" => Some(443),
                    _ => None,
                };
                match self.port.filter(|p| Some(*p) != default) {
                    Some(port) => format!("{}://{}:{port}", self.scheme, self.host),
                    None => format!("{}://{}", self.scheme, self.host),
                }
            }
        }

        fn secret() -> impl Strategy<Value = String> {
            "S[A-Za-z0-9]{11,20}"
        }

        fn secret_url() -> impl Strategy<Value = SecretUrl> {
            (
                prop::sample::select(vec!["http", "https", "ws", "wss"]),
                "[a-z]{1,8}(\\.[a-z]{1,8}){0,2}",
                prop::option::of(1u16..),
                prop::option::of((secret(), secret())),
                prop::option::of(secret()),
                prop::option::of(secret()),
                prop::option::of(secret()),
            )
                .prop_map(|(scheme, host, port, user, path, query, fragment)| {
                    SecretUrl {
                        scheme,
                        host,
                        port,
                        user,
                        path,
                        query,
                        fragment,
                    }
                })
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(512))]

            /// A URL in an error text is cut to scheme, host and port: no
            /// credential, path, query or fragment is left, and the text
            /// around it is kept.
            #[test]
            fn prop_redact_urls_leaves_only_the_origin(
                url in secret_url(),
                before in "([a-z ]{0,12} )?",
                after in prop::sample::select(vec!["", ": timed out", ") refused", ", retrying", "\" x"]),
            ) {
                let text = format!("{before}{}{after}", url.text());
                let redacted = redact_urls(&text);
                for secret in url.secrets() {
                    prop_assert!(!redacted.contains(secret), "{} in {}", secret, redacted);
                }
                prop_assert_eq!(url_origin(&url.text()), url.origin());
                prop_assert_eq!(redacted, format!("{before}{}{after}", url.origin()));
            }
        }
    }
}
