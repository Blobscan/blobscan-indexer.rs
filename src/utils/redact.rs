//! Endpoint URLs carry credentials: QuickNode and similar providers put the API key in the
//! path (`https://name.quiknode.pro/<key>/eth/v1/...`), others in the query or the user info.
//! The clients log the URL of a failed request, and a reqwest error prints it too, so every URL
//! that reaches a log goes through `redact_url` first.

use url::Url;

const REDACTED: &str = "REDACTED";

/// `url` without its credentials: no user info, the query values replaced, and every path
/// segment that looks like a key replaced. The host and the rest of the path stay, so that the
/// log still tells which endpoint and which call failed.
pub fn redact_url(url: &Url) -> String {
    let mut url = url.clone();

    let _ = url.set_username("");
    let _ = url.set_password(None);

    if let Some(segments) = url.path_segments() {
        let path = segments
            .map(|segment| {
                if looks_like_a_key(segment) {
                    REDACTED
                } else {
                    segment
                }
            })
            .collect::<Vec<_>>()
            .join("/");

        url.set_path(&path);
    }

    if url.query().is_some() {
        let keys = url
            .query_pairs()
            .map(|(key, _)| key.into_owned())
            .collect::<Vec<_>>();
        let mut pairs = url.query_pairs_mut();

        pairs.clear();
        for key in keys {
            pairs.append_pair(&key, REDACTED);
        }
    }

    url.to_string()
}

/// `text` with every `http://` or `https://` URL in it passed through `redact_url`. For error
/// messages that other crates build: alloy's HTTP transport, for one, wraps a reqwest error that
/// prints the URL of the execution endpoint.
pub fn redact_urls_in(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(start) = next_url_start(rest) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];

        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '<' | '>' | ','))
            .unwrap_or(rest.len());
        let candidate = &rest[..end];

        match Url::parse(candidate) {
            Ok(url) => out.push_str(&redact_url(&url)),
            Err(_) => out.push_str(candidate),
        }

        rest = &rest[end..];
    }

    out.push_str(rest);
    out
}

fn next_url_start(text: &str) -> Option<usize> {
    [text.find("http://"), text.find("https://")]
        .into_iter()
        .flatten()
        .min()
}

/// A long run of letters and digits (`-` and `_` allowed) that is not a hex value (`0x…`, a
/// block root or hash, which the log needs) and not a number (a slot). Route names are words:
/// `blockchain-sync-state` has no digit and is shorter than 32 characters.
fn looks_like_a_key(segment: &str) -> bool {
    segment.len() >= 20
        && !segment.starts_with("0x")
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !segment.chars().all(|c| c.is_ascii_digit())
        && (segment.chars().any(|c| c.is_ascii_digit()) || segment.len() >= 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(url: &str) -> String {
        redact_url(&Url::parse(url).unwrap())
    }

    #[test]
    fn redacts_a_key_in_the_path() {
        let url = "https://name-of-endpoint.ethereum-hoodi.quiknode.pro/0123456789abcdef0123456789abcdef01234567/eth/v1/beacon/blob_sidecars/0x1bd722a6373d5a68ea770c9b3adda2681abd509152736a1dbb2df5098948ad11";

        assert_eq!(
            redact(url),
            "https://name-of-endpoint.ethereum-hoodi.quiknode.pro/REDACTED/eth/v1/beacon/blob_sidecars/0x1bd722a6373d5a68ea770c9b3adda2681abd509152736a1dbb2df5098948ad11"
        );
    }

    #[test]
    fn redacts_alphabetic_keys_and_keys_with_dashes() {
        assert_eq!(
            redact("https://eth.example.com/v2/abcdefghijklmnopqrstuvwxyzABCDEF"),
            "https://eth.example.com/v2/REDACTED"
        );
        assert_eq!(
            redact("https://eth.example.com/v2/aB3-dE6_gH9-jK2_mN5-pQ8"),
            "https://eth.example.com/v2/REDACTED"
        );
    }

    #[test]
    fn keeps_routes_slots_and_roots() {
        for url in [
            "http://blobscan-api:3001/blockchain-sync-state",
            "http://blobscan-api:3001/indexer/block-txs-blobs",
            "http://beacon:5052/eth/v2/beacon/blocks/4539627",
            "http://beacon:5052/eth/v1/beacon/headers/12345678901234567890123",
            "http://beacon:5052/eth/v1/events?topics=head&topics=finalized_checkpoint",
        ] {
            let expected = if url.contains('?') {
                "http://beacon:5052/eth/v1/events?topics=REDACTED&topics=REDACTED"
            } else {
                url
            };

            assert_eq!(redact(url), expected);
        }
    }

    #[test]
    fn redacts_user_info_and_query_values() {
        assert_eq!(
            redact("https://user:secret@eth.example.com/rpc?apikey=s3cr3t&chain=1"),
            "https://eth.example.com/rpc?apikey=REDACTED&chain=REDACTED"
        );
    }

    #[test]
    fn redacts_the_urls_in_a_message() {
        let message = "error sending request for url (https://name.quiknode.pro/0123456789abcdef0123456789abcdef01234567/): connection refused, see http://blobscan-api:3001/blockchain-sync-state";

        assert_eq!(
            redact_urls_in(message),
            "error sending request for url (https://name.quiknode.pro/REDACTED/): connection refused, see http://blobscan-api:3001/blockchain-sync-state"
        );
        assert_eq!(redact_urls_in("no url here"), "no url here");
    }
}
