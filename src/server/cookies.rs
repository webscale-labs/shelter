//! Reads the cookies of a request that has no request context, as `RequestContext::cookie` of Treat reads
//! the others.
//!
//! A page can add cookies with any bytes, also for the hosts of its neighbours. They must not hide one of
//! ours, or pass for it: browsers let a page set `__Host-` names that begin with a space outside ASCII.

use treat::axum::http::{HeaderMap, header};

/// The name and the value of a part of a `Cookie` header.
pub(crate) fn split(cookie: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = cookie.iter().position(|byte| *byte == b'=')?;
    Some((trimmed(&cookie[..at]), trimmed(&cookie[at + 1..])))
}

/// The value of the first cookie `name` of `headers`.
pub(crate) fn value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let cookies = headers.get_all(header::COOKIE).iter();
    cookies
        .flat_map(|cookies| cookies.as_bytes().split(|byte| *byte == b';'))
        .filter_map(split)
        .filter(|(given, _)| *given == name.as_bytes())
        .find_map(|(_, value)| std::str::from_utf8(value).ok())
}

fn trimmed(mut text: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] | [rest @ .., b' ' | b'\t'] = text {
        text = rest;
    }
    text
}
