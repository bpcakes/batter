use crate::{
    client::Client,
    decided::{DecidedExchange, Verdict},
    exchange::{Exchange, StartRefusal},
    limits::ResponseLimit,
    send,
};
use bytes::Bytes;
use http::{
    HeaderMap, HeaderName, HeaderValue, Method,
    header::{
        ACCEPT, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, EXPECT, HOST, PROXY_AUTHORIZATION, TE,
        TRAILER, TRANSFER_ENCODING, UPGRADE,
    },
};
use http_body_util::Full;
use std::fmt;
use tokio::time::Instant;
use url::Url;

fn reserved(name: &HeaderName) -> bool {
    [
        HOST,
        CONTENT_LENGTH,
        TRANSFER_ENCODING,
        CONNECTION,
        UPGRADE,
        TE,
        TRAILER,
        EXPECT,
        PROXY_AUTHORIZATION,
        CONTENT_TYPE,
    ]
    .contains(name)
        || name == "keep-alive"
        || name == "proxy-connection"
}

/// Unvalidated request builder; [`RequestDraft::prepare`] validates and reports the first
/// error. `Debug` redacts method, path, query, headers, and body.
#[must_use = "a draft sends nothing until it is prepared and sent"]
pub struct RequestDraft {
    client: Client,
    url: Url,
    method: Method,
    segments: Vec<String>,
    trailing_slash: bool,
    query: Vec<(String, String)>,
    headers: HeaderMap,
    body: Option<(HeaderValue, Bytes)>,
    error: Option<PrepareError>,
}

impl RequestDraft {
    pub(crate) fn new(client: Client, url: Url, method: Method, segments: Vec<String>) -> Self {
        Self {
            client,
            url,
            method,
            segments,
            trailing_slash: false,
            query: Vec::new(),
            headers: HeaderMap::new(),
            body: None,
            error: None,
        }
    }

    /// Append a single trailing `/` to the request path (idempotent; origin root stays `/`).
    /// Path segments must still pass standard validation.
    pub fn trailing_slash(mut self) -> Self {
        self.trailing_slash = true;
        self
    }

    /// Append a header with its value marked sensitive (redacted in `Debug`). Framing headers
    /// and `Content-Type` fail with [`PrepareError::ReservedHeader`] (use [`RequestDraft::body`]
    /// or [`RequestDraft::json`]); `Accept` defaults to `*/*` only if omitted.
    pub fn header(mut self, name: HeaderName, mut value: HeaderValue) -> Self {
        if reserved(&name) {
            self.fail(PrepareError::ReservedHeader);
        } else {
            value.set_sensitive(true);
            self.headers.append(name, value);
        }
        self
    }

    /// Append a form-encoded query parameter. Omitted from all returned types, though still
    /// visible to the provider and intermediaries (avoid passing credentials in queries).
    pub fn query(mut self, name: &str, value: &str) -> Self {
        self.query.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Set a JSON body with `Content-Type: application/json`; serialization errors or
    /// duplicate bodies are reported by [`RequestDraft::prepare`].
    pub fn json<T: serde::Serialize + ?Sized>(self, value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(bytes) => self.body(HeaderValue::from_static("application/json"), bytes),
            Err(_) => {
                let mut draft = self;
                draft.fail(PrepareError::Json);
                draft
            }
        }
    }

    /// Set the body and its content type. A second body is reported by
    /// [`RequestDraft::prepare`].
    pub fn body(mut self, content_type: HeaderValue, body: impl Into<Bytes>) -> Self {
        if self.body.is_some() {
            self.fail(PrepareError::BodyAlreadySet);
        } else {
            self.body = Some((content_type, body.into()));
        }
        self
    }

    /// Validate and build the request. No connection is made.
    ///
    /// ```
    /// use batter_outbound_http::{Client, ConnectTimeout, Origin, PrepareError, http::Method};
    /// use std::time::Duration;
    ///
    /// let client = Client::new(
    ///     Origin::https("https://provider.example").unwrap(),
    ///     ConnectTimeout::new(Duration::from_secs(5)).unwrap(),
    /// )
    /// .unwrap();
    /// let refused = client.request(Method::GET, ["v1", ".."]).prepare();
    /// assert_eq!(refused.err(), Some(PrepareError::DotSegment));
    /// ```
    pub fn prepare(self) -> Result<PreparedRequest, PrepareError> {
        if let Some(error) = self.error {
            return Err(error);
        }
        if self.method == Method::CONNECT {
            return Err(PrepareError::ConnectMethod);
        }
        let Self {
            client,
            mut url,
            method,
            segments,
            trailing_slash,
            query,
            mut headers,
            body,
            ..
        } = self;
        for segment in &segments {
            if segment.is_empty() {
                return Err(PrepareError::EmptySegment);
            }
            if segment == "." || segment == ".." {
                return Err(PrepareError::DotSegment);
            }
            // Servers that strip `;` path parameters would read "..;x" as "..".
            match segment.split(';').next() {
                Some("") => return Err(PrepareError::EmptySegment),
                Some("." | "..") => return Err(PrepareError::DotSegment),
                _ => {}
            }
            // URL parsing deletes these before applying its dot-segment rules,
            // so ".\t." would otherwise become ".." and remove a path level.
            if segment.contains(['\t', '\n', '\r']) {
                return Err(PrepareError::ControlCharacter);
            }
        }
        if !segments.is_empty() {
            let mut path = url.path_segments_mut().map_err(|()| PrepareError::Build)?;
            path.pop_if_empty().extend(&segments);
            if trailing_slash {
                path.push("");
            }
        }
        let expected = (segments.len() + usize::from(trailing_slash)).max(1);
        if url.path_segments().map(Iterator::count) != Some(expected) {
            return Err(PrepareError::Build);
        }
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(&query);
        }
        let uri = http::Uri::try_from(url.as_str()).map_err(|_| PrepareError::InvalidUri)?;
        let authority = uri.authority().ok_or(PrepareError::Build)?;
        headers
            .entry(ACCEPT)
            .or_insert(HeaderValue::from_static("*/*"));
        headers.insert(
            HOST,
            HeaderValue::from_str(authority.as_str()).map_err(|_| PrepareError::Build)?,
        );
        let bytes = if let Some((content_type, bytes)) = body {
            headers.insert(CONTENT_TYPE, content_type);
            headers.insert(CONTENT_LENGTH, HeaderValue::from(bytes.len()));
            bytes
        } else {
            Bytes::new()
        };
        let mut request = http::Request::builder()
            .method(method)
            .uri(uri.path_and_query().map_or("/", |path| path.as_str()))
            .body(Full::new(bytes))
            .map_err(|_| PrepareError::Build)?;
        *request.headers_mut() = headers;
        Ok(PreparedRequest { client, request })
    }

    fn fail(&mut self, error: PrepareError) {
        self.error.get_or_insert(error);
    }
}

impl fmt::Debug for RequestDraft {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RequestDraft { .. }")
    }
}

/// Validated single-use request (not `Clone`; re-prepare to retry). `Debug` redacts all
/// request contents.
///
/// ```compile_fail,E0599
/// # use batter_outbound_http::PreparedRequest;
/// fn twice(request: PreparedRequest) -> (PreparedRequest, PreparedRequest) {
///     (request.clone(), request)
/// }
/// ```
///
/// ```compile_fail,E0382
/// # use batter_outbound_http::{PreparedRequest, ResponseLimit};
/// async fn twice(request: PreparedRequest, deadline: tokio::time::Instant, limit: ResponseLimit) {
///     let _first = request.send(deadline, limit).await;
///     let _second = request.send(deadline, limit).await;
/// }
/// ```
#[must_use = "a prepared request sends nothing until it is sent"]
pub struct PreparedRequest {
    pub(crate) client: Client,
    pub(crate) request: http::Request<Full<Bytes>>,
}

impl PreparedRequest {
    /// Send the request once on a fresh connection, finishing at least [`crate::RESERVE`] before
    /// `deadline` (requires Tokio with time enabled). Refuses to start below `RESERVE +`
    /// `MINIMUM_ATTEMPT`; dropping after handoff must be treated as [`Exchange::Unknown`].
    pub async fn send(self, deadline: Instant, limit: ResponseLimit) -> Exchange {
        send::run(
            self.client,
            self.request,
            deadline,
            limit,
            std::future::pending(),
            || false,
        )
        .await
    }

    /// Like [`PreparedRequest::send`], invoking `decide` inside the exchange after setup and
    /// immediately before handoff with `deadline` minus [`crate::RESERVE`]. Stops yield
    /// [`DecidedExchange::NotAsked`] or [`DecidedExchange::Undecided`]; dropping this future
    /// forfeits the outcome (treat as possibly handed off), and panics in `decide` propagate.
    ///
    /// ```no_run
    /// use batter_outbound_http::{
    ///     Client, ConnectTimeout, DecidedExchange, Handed, Origin, ResponseLimit, Verdict,
    ///     http::Method,
    /// };
    /// use std::time::Duration;
    /// use tokio::time::Instant;
    ///
    /// /// The application's own last check, bounded by the exchange deadline.
    /// async fn still_authorized(_until: Instant) -> bool {
    ///     true
    /// }
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let client = Client::new(
    ///     Origin::https("https://provider.example")?,
    ///     ConnectTimeout::new(Duration::from_secs(5))?,
    /// )?;
    /// let request = client.request(Method::POST, ["v1", "effects"]).prepare()?;
    /// let deadline = Instant::now() + Duration::from_secs(10);
    /// let limit = ResponseLimit::new(16 * 1024)?;
    /// let outcome = request
    ///     .send_decided(deadline, limit, async |exchange_deadline| {
    ///         if still_authorized(exchange_deadline).await {
    ///             Verdict::Allow("authorized")
    ///         } else {
    ///             Verdict::Refuse("revoked")
    ///         }
    ///     })
    ///     .await;
    /// match outcome {
    ///     // Nothing of this attempt was handed off.
    ///     DecidedExchange::NotAsked(_) | DecidedExchange::Undecided(_) => {}
    ///     DecidedExchange::Refused(_why, _) => {}
    ///     DecidedExchange::AllowedUnsent(_grant, _unsent) => {}
    ///     // Handed off: keep the dispatch fence, reconcile `Unknown`, and read
    ///     // `Responded` as the provider documents it.
    ///     DecidedExchange::Handed(_grant, Handed::Unknown(_)) => {}
    ///     DecidedExchange::Handed(_grant, Handed::Responded(_response)) => {}
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn send_decided<A, R>(
        self,
        deadline: Instant,
        limit: ResponseLimit,
        decide: impl AsyncFnOnce(Instant) -> Verdict<A, R>,
    ) -> DecidedExchange<A, R> {
        send::decided::run(
            self.client,
            self.request,
            deadline,
            limit,
            std::future::pending(),
            || false,
            move |exchange_deadline| {
                if Instant::now() >= exchange_deadline {
                    Err(StartRefusal::DeadlineTooClose)
                } else {
                    Ok(((), decide(exchange_deadline)))
                }
            },
        )
        .await
    }
}

impl fmt::Debug for PreparedRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PreparedRequest { .. }")
    }
}

/// Why a request could not be prepared. The message carries no request data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PrepareError {
    /// An empty path segment, or one whose part before a `;` is empty, would
    /// change the target path.
    #[error("a path segment is empty")]
    EmptySegment,
    /// URL normalization would silently drop a `.` or `..` segment, and servers
    /// that strip `;` path parameters would treat `..;x` the same way.
    #[error("a path segment is a dot segment")]
    DotSegment,
    /// URL parsing deletes tab, line feed and carriage return from a segment,
    /// which could turn it into a dot segment or an empty one.
    #[error("a path segment contains a tab, line feed or carriage return")]
    ControlCharacter,
    /// The URL is not a valid HTTP request target, for example because it is
    /// longer than the `http` crate accepts.
    #[error("the request URL is not a valid HTTP URI")]
    InvalidUri,
    /// The header is managed by the exchange.
    #[error("the header is managed by the exchange and cannot be set")]
    ReservedHeader,
    /// Only one body can be set.
    #[error("the request body was set more than once")]
    BodyAlreadySet,
    /// The value could not be serialized as JSON.
    #[error("the JSON body could not be serialized")]
    Json,
    /// `CONNECT` opens a tunnel, which is not a provider request.
    #[error("the CONNECT method cannot be sent through an exchange")]
    ConnectMethod,
    /// Defense-in-depth failure if HTTP request construction or URL segment normalization fails.
    #[error("the HTTP request could not be built")]
    Build,
}

#[cfg(test)]
mod tests {
    use crate::{Client, ConnectTimeout, Origin};
    use http::{HeaderName, HeaderValue, Method};
    use std::time::Duration;

    #[test]
    fn every_caller_header_value_is_marked_sensitive() {
        let client = Client::new(
            Origin::https("https://provider.example").unwrap(),
            ConnectTimeout::new(Duration::from_secs(5)).unwrap(),
        )
        .unwrap();
        let prepared = client
            .request(Method::POST, ["v1"])
            .header(
                HeaderName::from_static("authorization"),
                HeaderValue::from_static("credential"),
            )
            .header(
                HeaderName::from_static("x-api-key"),
                HeaderValue::from_static("key"),
            )
            .header(
                http::header::ACCEPT,
                HeaderValue::from_static("application/json"),
            )
            .json(&1)
            .prepare()
            .unwrap();
        let headers = prepared.request.headers();
        for name in ["authorization", "x-api-key", "accept", "content-type"] {
            let value = headers.get(name).expect("header present");
            assert_eq!(value.is_sensitive(), name != "content-type", "{name}");
        }
        assert!(!format!("{headers:?}").contains("credential"));
    }
}
