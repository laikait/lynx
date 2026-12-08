//! The ids a request is known by: `X-Request-Id` and `X-Correlation-Id` on its
//! response, and `request_id` and `correlation_id` in every log line written
//! while it is handled. See [`lynx_core::RequestId`].

use http::HeaderMap;

/// The header a request's id is read from and sent back in.
pub const REQUEST_ID_HEADER: &str = "x-request-id";

/// The header a correlation id is read from, and sent back in when it is not
/// the request's own id.
pub const CORRELATION_ID_HEADER: &str = "x-correlation-id";

/// The id a proxy sent in `header`, if it sent exactly one usable one.
pub(crate) fn sent<T>(headers: &HeaderMap, header: &str, parse: fn(&str) -> Option<T>) -> Option<T> {
    let mut values = headers.get_all(header).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    parse(value.to_str().ok()?)
}

#[cfg(test)]
mod tests {
    use lynx_core::RequestId;

    use super::*;

    #[test]
    fn two_ids_in_one_request_are_neither() {
        let mut headers = HeaderMap::new();
        headers.append(REQUEST_ID_HEADER, "first-id-123".parse().unwrap());
        let read = |headers: &HeaderMap| sent(headers, REQUEST_ID_HEADER, RequestId::parse);
        assert_eq!(read(&headers).unwrap().as_str(), "first-id-123");
        headers.append(REQUEST_ID_HEADER, "second-id-456".parse().unwrap());
        assert!(read(&headers).is_none());
    }
}
