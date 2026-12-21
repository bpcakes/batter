use super::{
    ProbePath,
    pattern::{Segment, SharedPath, parse, shared_path},
};
use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
};
use std::sync::OnceLock;
use tower::ServiceExt;

#[derive(Clone, Copy)]
struct GuardedRouteMatch;

async fn report_guarded_route_match() -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.extensions_mut().insert(GuardedRouteMatch);
    response
}

fn inventory<'a>(patterns: impl IntoIterator<Item = &'a String>) -> Router {
    patterns
        .into_iter()
        .fold(Router::new().without_v07_checks(), |inventory, pattern| {
            inventory.route(pattern, any(report_guarded_route_match))
        })
}

async fn reports_match(inventory: &Router, request: Request) -> bool {
    let response = inventory
        .clone()
        .oneshot(request)
        .await
        .expect("Axum routers are infallible services");
    response.extensions().get::<GuardedRouteMatch>().is_some()
}

fn inspection(path: &str) -> Result<Request, axum::http::Error> {
    Request::builder()
        .method(Method::OPTIONS)
        .uri(path)
        .body(Body::empty())
}

pub(super) async fn claims_probe(patterns: &[String], probes: &[ProbePath]) -> bool {
    let inventory = inventory(patterns);
    for path in probes {
        let request =
            inspection(path.as_str()).expect("validated probe path forms an HTTP request");
        if reports_match(&inventory, request).await {
            return true;
        }
    }
    false
}

struct Route<'a> {
    path: &'a String,
    // Shared across `.await` points during validation, so `Sync` keeps `assemble` `Send`.
    segments: OnceLock<Option<Vec<Segment>>>,
}

impl Route<'_> {
    fn parsed(&self) -> Option<&[Segment]> {
        self.segments.get_or_init(|| parse(self.path)).as_deref()
    }
}

pub(super) struct Group<'a> {
    pub(super) name: &'static str,
    guarded: Vec<Route<'a>>,
    declared: Vec<Vec<Route<'a>>>,
}

impl<'a> Group<'a> {
    pub(super) fn new(
        name: &'static str,
        guarded: &'a [String],
        declared: impl Iterator<Item = &'a [String]>,
    ) -> Self {
        // A single router needs no pair checks. Parse on first use and
        // retain even a failed parse for the rest of this validation.
        let routes = |paths: &'a [String]| {
            paths
                .iter()
                .map(|path| Route {
                    path,
                    segments: OnceLock::new(),
                })
                .collect()
        };
        Self {
            name,
            guarded: routes(guarded),
            declared: declared.map(routes).collect(),
        }
    }

    fn all(&self) -> impl Iterator<Item = &Route<'a>> + Clone {
        self.declared.iter().flatten().chain(&self.guarded)
    }

    pub(super) async fn declared_overlap(&self) -> bool {
        for (index, declared) in self.declared.iter().enumerate() {
            if share_path(declared.iter(), self.guarded.iter()).await {
                return true;
            }
            for other in &self.declared[index + 1..] {
                if share_path(declared.iter(), other.iter()).await {
                    return true;
                }
            }
        }
        false
    }
}

pub(super) async fn overlapping_groups(
    groups: &[Group<'_>],
) -> Option<(&'static str, &'static str)> {
    for (index, first) in groups.iter().enumerate() {
        for second in &groups[index + 1..] {
            if share_path(first.all(), second.all()).await {
                return Some((first.name, second.name));
            }
        }
    }
    None
}

async fn share_path<'a>(
    first: impl Iterator<Item = &'a Route<'a>>,
    second: impl Iterator<Item = &'a Route<'a>> + Clone,
) -> bool {
    for first in first {
        for second in second.clone() {
            let shared = match shared_path(first.parsed(), second.parsed()) {
                SharedPath::Disjoint => false,
                SharedPath::Unanalyzed => true,
                SharedPath::Witness(path) => witnessed(first.path, second.path, &path).await,
            };
            if shared {
                return true;
            }
        }
    }
    false
}

async fn witnessed(first: &String, second: &String, path: &str) -> bool {
    let (Ok(first_request), Ok(second_request)) = (inspection(path), inspection(path)) else {
        return true;
    };
    if first_request.uri().path() != path {
        return true;
    }
    reports_match(&inventory([first]), first_request).await
        && reports_match(&inventory([second]), second_request).await
}

#[cfg(test)]
mod tests;
