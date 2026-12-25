//! Errors for the log. A request's address can hold a token.

/// The error and its causes on one line, with the query string and the
/// sign-in of every address left out.
pub(crate) fn error(error: &anyhow::Error) -> String {
    addresses(&format!("{error:#}"))
}

fn addresses(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, address) = rest.split_at(at + 3);
        out.push_str(before);
        let end = address
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\''))
            .unwrap_or(address.len());
        let (address, after) = address.split_at(end);
        let (address, query) = match address.find(['?', '#']) {
            Some(n) => (&address[..n], true),
            None => (address, false),
        };
        let host = address.find('/').unwrap_or(address.len());
        let start = address[..host].rfind('@').map_or(0, |n| n + 1);
        out.push_str(&address[start..]);
        if query {
            out.push_str("?…");
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_lose_their_query_and_sign_in() {
        assert_eq!(
            addresses("for url (https://user:secret@example.org/a?token=secret): timed out"),
            "for url (https://example.org/a?…): timed out"
        );
        assert_eq!(
            addresses("postgres://u:p@host/db and http://x.test/path"),
            "postgres://host/db and http://x.test/path"
        );
        assert_eq!(addresses("fixture mode"), "fixture mode");
    }
}
