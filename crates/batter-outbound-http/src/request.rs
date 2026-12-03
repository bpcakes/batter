//! Request preparation: every construction failure happens here.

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

/// Headers whose values the exchange owns. Framing and hop-by-hop headers
/// would change how the request is delimited or routed, and `Content-Type`
/// travels with its body.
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

/// A request being assembled. Nothing is validated or sent until
/// [`RequestDraft::prepare`], which reports the first problem found.
///
/// `Debug` shows nothing about the method, path, query, headers or body.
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

    /// End the request path with a slash, for endpoints where `/items/` is
    /// distinct from `/items`. Calling this repeatedly still adds only one
    /// slash; the origin root remains `/`. Path segments must still be nonempty
    /// and pass normal validation.
    pub fn trailing_slash(mut self) -> Self {
        self.trailing_slash = true;
        self
    }

    /// Append a header. Its value is always marked sensitive, so it is hidden
    /// from `Debug` output of the request and its headers.
    ///
    /// `Host`, `Content-Length`, `Transfer-Encoding`, `Connection`, `Upgrade`,
    /// `TE`, `Trailer`, `Expect`, `Keep-Alive`, `Proxy-Connection`,
    /// `Proxy-Authorization` and `Content-Type` are refused with
    /// [`PrepareError::ReservedHeader`]. Set the content type with
    /// [`RequestDraft::body`] or [`RequestDraft::json`].
    /// `Accept` remains caller-owned; preparation supplies `*/*` only when
    /// no `Accept` value was supplied.
    pub fn header(mut self, name: HeaderName, mut value: HeaderValue) -> Self {
        if reserved(&name) {
            self.fail(PrepareError::ReservedHeader);
        } else {
            value.set_sensitive(true);
            self.headers.append(name, value);
        }
        self
    }

    /// Append a form-encoded query parameter.
    ///
    /// The exchange keeps the query out of every value it returns, but the
    /// provider and any intermediary still see it. Prefer headers or the body
    /// for credentials when the provider allows it.
    pub fn query(mut self, name: &str, value: &str) -> Self {
        self.query.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Set a JSON body with `Content-Type: application/json`.
    ///
    /// A serialization failure or a second body is reported by
    /// [`RequestDraft::prepare`].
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
        // Every segment must survive URL normalization as exactly one segment.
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

/// A validated request that can be sent exactly once.
///
/// It is not `Clone`: a second attempt needs a new preparation, which keeps
/// every send visible in the application's own code.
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
///
/// `Debug` shows nothing about the request.
#[must_use = "a prepared request sends nothing until it is sent"]
pub struct PreparedRequest {
    pub(crate) client: Client,
    pub(crate) request: http::Request<Full<Bytes>>,
}

impl PreparedRequest {
    /// Send the request once and classify what happened before `deadline`.
    ///
    /// The exchange returns no later than [`crate::RESERVE`] before `deadline`,
    /// apart from scheduling delay and any poll that blocks (see the crate's
    /// Limits). It does not start when less than `RESERVE + MINIMUM_ATTEMPT`
    /// remains. `RESERVE` only lets the classification arrive before the
    /// deadline; recording a durable outcome needs its own budget, such as a
    /// reserved finalization phase. Each exchange owns a fresh connection and
    /// drives it in this future, with deadline checks at handoff and writes.
    /// Expiry during setup returns [`Exchange::NotStarted`].
    /// Dropping this future after the request was
    /// handed to the connection produces no outcome; treat that as
    /// [`Exchange::Unknown`]. Must run inside a Tokio runtime with its time
    /// driver enabled.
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

    /// Send the request once, asking `decide` after connection setup succeeds
    /// and immediately before the request is handed to the connection.
    ///
    /// Entry checks and connection setup are those of
    /// [`PreparedRequest::send`], except that the setup wait also reads
    /// cancellation and both deadlines directly before every poll, so a task
    /// that leaves it no cooperative budget still sees them. `decide` is never
    /// invoked when they stop the exchange ([`DecidedExchange::NotAsked`]). After
    /// setup and the initial idle read, the exchange checks cancellation and
    /// the deadline again immediately before invoking `decide`. A stop here
    /// also returns `NotAsked`. The decision receives the exchange deadline, `deadline`
    /// minus [`crate::RESERVE`], and its future is polled inside this
    /// exchange future, never spawned. No request byte can be written while it
    /// decides. Each poll reads the idle connection before it asks the
    /// decision, and no read follows before the handoff. An end that the
    /// exchange's own idle read returned before the verdict (a peer close, a
    /// TLS `close_notify` included, bytes sent before any request, or a
    /// connection failure) yields `AllowedUnsent(ConnectionEnded)` with no
    /// request bytes at the peer; a refusal in the same situation is
    /// `Refused`. A stop that is ready when an allow verdict arrives outranks
    /// the end: the outcome is then `AllowedUnsent` with the stop's reason.
    /// An allow verdict that arrives with no stop ready while the connection is
    /// still running is handed off: `Handed` with `Unknown`, or `Responded` when
    /// bytes the peer sent early are read as the response. While the connection runs, no stop is
    /// ready and the task has no cooperative budget left, the exchange yields
    /// instead of asking the decision, so the next poll's read can look. Which
    /// ends Tokio's read returns is upstream runtime behaviour.
    ///
    /// - A decision still pending when the exchange deadline passes is
    ///   dropped: [`DecidedExchange::Undecided`]. The clock is read directly,
    ///   so a decision that spends the task's cooperative budget cannot hide an
    ///   elapsed timer.
    /// - A completed decision is always reported, even when the deadline passed
    ///   in the same poll: [`DecidedExchange::Refused`], or
    ///   [`DecidedExchange::AllowedUnsent`] with the allow value.
    /// - After an allow verdict only synchronous checks run before the handoff:
    ///   the exchange deadline, then whether the connection was seen to end.
    ///   There is no await between the verdict and the handoff, and no
    ///   application code: the completed decision future is dropped right after
    ///   the request is queued, or when the exchange returns without one.
    /// - After handoff, the exchange behaves exactly as `send`:
    ///   [`DecidedExchange::Handed`] carries the allow value and the same
    ///   `Unknown` or `Responded` evidence.
    ///
    /// The decision gets no budget of its own: it shares the exchange
    /// deadline, which bounds setup, the decision and the response together.
    /// Dropping this future drops the decision future and the connection and
    /// produces no outcome, wherever it was; treat a lost exchange as possibly
    /// handed off, as `Unknown`. A panic in `decide` propagates. What the
    /// decision checks, and anything it changes, stay with the application.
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
    /// The HTTP request could not be built, or a segment did not survive URL
    /// normalization as exactly one segment. Neither is reachable with the
    /// checks above and url 2.5.8; both stay as defence in depth.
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
