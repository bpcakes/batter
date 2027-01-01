use super::{
    BoundaryAssemblyError, GroupPolicy, GuardedRouter, ProbePath,
    declared::{Admitted, DeclaredRouter, Dispatch, Inspection},
    fallback::RenderedFallback,
    inventory,
};
use crate::{browser::PrivateResponsePolicy, low_level::operational_http};
use axum::{Router, middleware};

pub(super) struct Assembling {
    name: &'static str,
    policy: GroupPolicy,
    router: Router,
    response_routes: Option<GuardedRouter>,
    patterns: Vec<String>,
    declared: Vec<Declared>,
}

struct Declared {
    router: Router,
    patterns: Vec<String>,
    inspection: Inspection,
}

impl Assembling {
    pub(super) fn new(name: &'static str, policy: GroupPolicy, routes: GuardedRouter) -> Self {
        let GuardedRouter {
            router,
            route_patterns,
            declares_fallback: _,
            declared,
        } = routes;
        let declared = declared
            .into_iter()
            .map(|DeclaredRouter { router, patterns }| Declared {
                inspection: Inspection::new(&router),
                router,
                patterns,
            })
            .collect();
        Self {
            name,
            policy,
            router,
            patterns: route_patterns,
            response_routes: None,
            declared,
        }
    }

    pub(super) fn with_response_routes(mut self, routes: GuardedRouter) -> Self {
        if !routes.route_patterns.is_empty() {
            self.response_routes = Some(routes);
        }
        self
    }

    fn inventory(&self) -> inventory::Group<'_> {
        inventory::Group::new(
            self.name,
            &self.patterns,
            self.declared
                .iter()
                .map(|router| router.patterns.as_slice())
                .chain(
                    self.response_routes
                        .iter()
                        .map(|routes| routes.route_patterns.as_slice()),
                ),
        )
    }

    fn install(self, admitted: &mut Vec<Admitted>) -> Router {
        let Self {
            policy,
            router,
            response_routes,
            declared,
            ..
        } = self;
        for Declared {
            router,
            patterns,
            inspection,
        } in declared
        {
            let served = policy
                .clone()
                .apply(router)
                .layer(middleware::from_fn(operational_http));
            admitted.push(Admitted::new(inspection, patterns, served));
        }
        let router = policy.apply(router);
        // Typed handlers already run admission before erasing the result into an Axum response.
        match response_routes {
            Some(routes) => router.merge(routes.router),
            None => router,
        }
    }
}

pub(super) async fn assemble(
    probes: Router,
    probe_policy: Option<PrivateResponsePolicy>,
    probe_paths: &[ProbePath],
    groups: Vec<Assembling>,
    fallback: Option<RenderedFallback>,
) -> Result<Router, BoundaryAssemblyError> {
    validate(&groups, probe_paths).await?;
    let mut groups = groups.into_iter();
    let default = groups.next().expect("the default group is assembled first");
    let mut admitted = Vec::new();
    let mut router = match probe_policy {
        Some(policy) => probes.layer(policy),
        None => probes,
    };
    for group in groups {
        router = router.merge(group.install(&mut admitted));
    }
    let default = default.install(&mut admitted);
    if let Some(fallback) = fallback {
        let fallbacks = fallback
            .into_router()
            .layer(middleware::from_fn(operational_http));
        return Ok(router
            .merge(default.reset_fallback())
            .reset_fallback()
            .layer(middleware::from_fn(operational_http))
            .fallback_service(Dispatch::new(admitted, fallbacks)));
    }
    if admitted.is_empty() {
        // With two default fallbacks Axum retains the second router's; a second
        // custom fallback also supersedes a first default. Named groups declare
        // no fallback, so merging the default group last retains its layered one.
        return Ok(router
            .merge(default)
            .layer(middleware::from_fn(operational_http)));
    }
    // Only the root fallback routes of the native router capture nothing, so
    // the default group's fallbacks, including nested ones below a capture,
    // move behind the dispatch there.
    let fallbacks = default.clone().layer(middleware::from_fn(operational_http));
    Ok(router
        .merge(default.reset_fallback())
        .layer(middleware::from_fn(operational_http))
        .fallback_service(Dispatch::new(admitted, fallbacks)))
}

async fn validate(
    groups: &[Assembling],
    probes: &[ProbePath],
) -> Result<(), BoundaryAssemblyError> {
    for group in groups {
        for declared in &group.declared {
            if !declared
                .inspection
                .serves_inventory(&declared.patterns)
                .await
            {
                return Err(BoundaryAssemblyError::RouteInventoryMismatch { group: group.name });
            }
        }
    }
    for group in groups {
        if let Some(routes) = &group.response_routes
            && inventory::claims_probe(&routes.route_patterns, probes).await
        {
            return Err(BoundaryAssemblyError::GuardedProbePath);
        }
        if inventory::claims_probe(&group.patterns, probes).await {
            return Err(BoundaryAssemblyError::GuardedProbePath);
        }
        for declared in &group.declared {
            if declared.inspection.claims_probe(probes).await {
                return Err(BoundaryAssemblyError::GuardedProbePath);
            }
        }
    }
    let inventories: Vec<_> = groups.iter().map(Assembling::inventory).collect();
    if let Some((first, second)) = inventory::overlapping_groups(&inventories).await {
        return Err(BoundaryAssemblyError::OverlappingGroupPaths { first, second });
    }
    for group in &inventories {
        if group.declared_overlap().await {
            return Err(BoundaryAssemblyError::OverlappingRouteInventory { group: group.name });
        }
    }
    Ok(())
}

#[cfg(test)]
mod benchmark;

#[cfg(test)]
mod tests {
    use super::{Assembling, BoundaryAssemblyError, GuardedRouter, validate};
    use crate::{HttpBoundary, RequestPolicy, ResponseConstructionBudget, RouteInventory};
    use axum::{Router, routing::get};
    use batter_core::lifecycle::ShutdownHandle;
    use std::{future::Future, time::Duration};

    fn assert_send<F: Future + Send>(_: &F) {}

    fn policy() -> RequestPolicy {
        RequestPolicy::new(
            ShutdownHandle::new_unapproved().operation_admission(),
            ResponseConstructionBudget::new(Duration::from_secs(1)).expect("positive budget"),
        )
    }

    #[test]
    fn assemble_future_is_send() {
        let boundary = HttpBoundary::new(policy());
        let guarded = GuardedRouter::new().route("/items", get(|| async {}));
        let future = boundary.assemble(guarded);
        assert_send(&future);
    }

    #[tokio::test]
    async fn cross_group_overlap_takes_precedence_over_within_group_overlap() {
        let router = Router::new().route("/shared", get(|| async {}));
        let inventory = RouteInventory::new(["/shared"]).expect("valid route inventory");
        let default = GuardedRouter::new()
            .route("/shared", get(|| async {}))
            .merge(GuardedRouter::from_router(router, inventory));
        let other = GuardedRouter::new().route("/shared", get(|| async {}));
        let groups = [
            Assembling::new("default", policy().into(), default),
            Assembling::new("other", policy().into(), other),
        ];
        assert_eq!(
            validate(&groups[..1], &[]).await,
            Err(BoundaryAssemblyError::OverlappingRouteInventory { group: "default" }),
            "default group alone must report its within-group overlap"
        );
        assert_eq!(
            validate(&groups, &[]).await,
            Err(BoundaryAssemblyError::OverlappingGroupPaths {
                first: "default",
                second: "other",
            }),
            "cross-group overlaps must take precedence over within-group overlaps"
        );
    }
}
