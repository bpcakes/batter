//! Schema for adapter-owned HTTP response-construction measurements.
//!
//! HTTP classification and recording belong to `batter-axum`. These definitions
//! let a recorder validate the catalog without depending on that adapter.

/// Terminal response constructions by route and result. Method-specific volume
/// is available from the duration histogram's count; keeping it off this counter
/// bounds the product of label domains.
pub const HTTP_RESPONSE_CONSTRUCTIONS: &str = "batter_http_response_constructions_total";
/// Boundary entry to response production or destruction, never body transmission.
pub const HTTP_RESPONSE_CONSTRUCTION_DURATION: &str =
    "batter_http_response_construction_duration_seconds";
/// Response constructions currently inside the outer HTTP observer.
pub const HTTP_RESPONSE_CONSTRUCTIONS_ACTIVE: &str = "batter_http_response_constructions_active";
/// Distinct matched templates retained for the process lifetime.
pub const HTTP_ROUTE_CAPACITY: usize = 64;
/// Maximum template length, in bytes. Longer templates coalesce as invalid.
pub const HTTP_ROUTE_MAX_LEN: usize = 96;
/// A request for which the router supplies no matched template.
pub const HTTP_UNMATCHED_ROUTE: &str = "<unmatched>";
/// Normalized method vocabulary; extension methods share `OTHER`.
pub const HTTP_METHODS: [&str; 10] = [
    "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH", "OTHER",
];
/// Status classes, a nonstandard response status, or abandonment before response.
pub const HTTP_RESULTS: [&str; 8] = [
    "1xx", "2xx", "3xx", "4xx", "5xx", "other", "dropped", "panicked",
];
/// Route table slots plus unmatched, invalid and overflow placeholders.
pub const HTTP_ROUTE_VALUES: usize = HTTP_ROUTE_CAPACITY + 3;
/// Complete-key bound for HTTP counters, histograms and active gauges.
pub const HTTP_MAX_SERIES: usize =
    HTTP_ROUTE_VALUES * (HTTP_RESULTS.len() + HTTP_METHODS.len() + 1);

/// Validate the bounded template spelling, not its provenance or routing.
///
/// Adapters must obtain templates from the router, never substitute a raw URI.
/// For example, `/items/{id}` is accepted; queries and control bytes are not.
/// ```
/// use batter_core::telemetry::metrics::catalog::http::valid_route_template;
/// assert!(valid_route_template("/items/{id}"));
/// assert!(!valid_route_template("/items?token=secret"));
/// ```
pub fn valid_route_template(route: &str) -> bool {
    route.starts_with('/')
        && route.len() <= HTTP_ROUTE_MAX_LEN
        && route
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-{}*:".contains(&byte))
}
