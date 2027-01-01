use axum::{
    Router,
    serve::{Listener, ListenerExt},
};
use batter_core::{
    RegistrationError,
    lifecycle::ShutdownSignal,
    registration::{Registration, RegistrationTarget},
};
use std::{fmt::Debug, future::IntoFuture, sync::Arc};

pub(crate) mod closing;
pub use closing::HttpClosing;
mod completion;
mod forced_close;

pub use forced_close::ForcedCloseIo;

/// Register a bound [`axum::serve::Listener`] and router as a supervised critical task.
/// Transfers listener ownership, acknowledges startup, and forcibly closes lingering I/O at
/// half the cancel allowance (a zero allowance aborts the task and skips cleanup). Does not
/// install `ConnectInfo` (see [`register_http_with_connect_info_in`]) or bound upgrades.
///
/// ```no_run
/// use axum::{Router, routing::get};
/// use batter_core::startup::ProtectedStartupScope;
/// use batter_axum::low_level::register_http_in;
///
/// async fn register(scope: &mut ProtectedStartupScope) -> Result<(), batter_core::BoxError> {
///     let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
///     let app = Router::new().route("/live", get(|| async { "live" }));
///     register_http_in::<ProtectedStartupScope>(scope, "http", listener, app)?;
///     Ok(())
/// }
///
/// async fn finish(running: &batter_core::lifecycle::RunningSupervisor)
///     -> Result<(), batter_core::BoxError>
/// {
///     running.wait_checked().await?;
///     Ok(())
/// }
/// ```
///
/// ```no_run
/// use axum::{Router, routing::get, serve::Listener};
/// use batter_core::registration::RegistrationTarget;
/// use batter_axum::low_level::register_http_in;
/// use std::fmt::Debug;
///
/// // `listener` may be a TcpListener, a UnixListener, or an application-owned
/// // listener that completes its TLS handshakes inside `accept`.
/// fn register<T, L>(scope: &mut T, listener: L) -> Result<(), batter_core::BoxError>
/// where
///     T: RegistrationTarget + ?Sized,
///     L: Listener,
///     L::Addr: Debug,
/// {
///     let app = Router::new().route("/live", get(|| async { "live" }));
///     register_http_in(scope, "http", listener, app)?;
///     Ok(())
/// }
/// ```
pub fn register_http_in<T: RegistrationTarget + ?Sized>(
    target: &mut T,
    name: &'static str,
    listener: impl Listener<Addr: Debug>,
    application: Router,
) -> Result<(), RegistrationError> {
    register_http_impl(target.registration(), name, listener, application)
}

/// Companion to [`register_http_in`] installing `ConnectInfo<L::Addr>` from the listener's
/// accepted peer address; forwarded proxy headers are not interpreted.
///
/// ```no_run
/// use axum::{Router, extract::ConnectInfo, routing::get};
/// use batter_core::registration::RegistrationTarget;
/// use batter_axum::low_level::register_http_with_connect_info_in;
/// use std::net::SocketAddr;
///
/// // Call from Startup::scoped after application resources are initialized.
/// async fn register<T: RegistrationTarget + ?Sized>(scope: &mut T)
///     -> Result<(), batter_core::BoxError>
/// {
///     let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
///     let router = Router::new().route("/peer", get(
///         |ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() },
///     ));
///     register_http_with_connect_info_in::<T>(scope, "http", listener, router)?;
///     Ok(())
/// }
/// ```
///
/// ```no_run
/// use axum::{Router, extract::ConnectInfo, routing::get, serve::Listener};
/// use batter_core::registration::RegistrationTarget;
/// use batter_axum::low_level::register_http_with_connect_info_in;
/// use std::net::SocketAddr;
///
/// fn register<T, L>(scope: &mut T, listener: L) -> Result<(), batter_core::BoxError>
/// where
///     T: RegistrationTarget + ?Sized,
///     L: Listener<Addr = SocketAddr>,
/// {
///     let router = Router::new().route("/peer", get(
///         |ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() },
///     ));
///     register_http_with_connect_info_in(scope, "http", listener, router)?;
///     Ok(())
/// }
/// ```
pub fn register_http_with_connect_info_in<T: RegistrationTarget + ?Sized>(
    target: &mut T,
    name: &'static str,
    listener: impl Listener<Addr: Clone + Debug + Sync + 'static>,
    application: Router,
) -> Result<(), RegistrationError> {
    register_peer_http_impl(target.registration(), name, listener, application)
}

fn register_http_impl<L>(
    registration: Registration<'_>,
    name: &'static str,
    listener: L,
    application: Router,
) -> Result<(), RegistrationError>
where
    L: Listener,
    L::Addr: Debug,
{
    register_gated(registration, name, move |gate, connections, draining, _| {
        // Serving a bare `Router` makes pinned Axum 0.8.9 clone and re-prepare
        // it, reapplying every lazily mapped layer, for each accepted
        // connection. The make-service prepares it once, as the peer path does.
        axum::serve(
            gate.listener(listener, connections.clone()),
            connections.track(application.into_make_service()),
        )
        .with_graceful_shutdown(draining)
    })
}

fn register_peer_http_impl<L>(
    registration: Registration<'_>,
    name: &'static str,
    listener: L,
    application: Router,
) -> Result<(), RegistrationError>
where
    L: Listener,
    L::Addr: Clone + Debug + Sync + 'static,
{
    register_gated(registration, name, move |gate, connections, draining, _| {
        axum::serve(
            gate.listener(listener, connections.clone())
                .tap_io(|_: &mut ForcedCloseIo<L::Io>| {}),
            connections.track(application.into_make_service_with_connect_info::<L::Addr>()),
        )
        .with_graceful_shutdown(draining)
    })
}

fn register_gated<S, F>(
    mut registration: Registration<'_>,
    name: &'static str,
    serve: S,
) -> Result<(), RegistrationError>
where
    S: FnOnce(&Arc<forced_close::Gate>, &completion::Connections, Draining, ShutdownSignal) -> F
        + Send
        + 'static,
    F: IntoFuture<Output = std::io::Result<()>> + Send,
    F::IntoFuture: Send,
{
    registration.register(name, move |startup| async move {
        let running = startup.acknowledge_started();
        let signal = running.signal();
        let gate = forced_close::Gate::new();
        let connections = completion::Connections::new();
        let draining: Draining = Box::pin({
            let signal = signal.clone();
            async move { signal.draining().await }
        });
        let serving = serve(&gate, &connections, draining, signal.clone());
        forced_close::serve(connections.after(serving), signal, gate).await?;
        Ok(running.stopped())
    })
}

type Draining = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;
