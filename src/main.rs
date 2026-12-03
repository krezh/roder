#![recursion_limit = "512"]

#[cfg(feature = "ssr")]
async fn serve_peer(
    listener: tokio::net::TcpListener,
    tls_config: std::sync::Arc<rustls::ServerConfig>,
    app: axum::Router,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    use axum::body::Body;
    use hyper::body::Incoming;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio_rustls::TlsAcceptor;
    use tower::ServiceExt;

    let acceptor = TlsAcceptor::from(tls_config);
    loop {
        let accepted = tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => accepted,
        };
        let (stream, address) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!("peer listener accept failed: {error}");
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let stream = match acceptor.accept(stream).await {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!(%address, "peer mTLS handshake failed: {error}");
                    return;
                }
            };
            let service = service_fn(move |request: hyper::Request<Incoming>| {
                let app = app.clone();
                async move { app.oneshot(request.map(Body::new)).await }
            });
            if let Err(error) = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
            {
                tracing::debug!(%address, "peer HTTP connection ended: {error}");
            }
        });
    }
}

// Server binary uses jemalloc: much lower RSS and fragmentation than glibc
// malloc for roder's long-lived, watch-heavy allocation pattern. Behind the
// `jemalloc` feature (enabled only in the production image) so local NixOS dev
// builds — where jemalloc's C source won't compile — are unaffected.
#[cfg(all(not(target_arch = "wasm32"), feature = "jemalloc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(feature = "ssr")]
#[tokio::main]
async fn main() {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("Failed to install rustls crypto provider");

    use axum::extract::DefaultBodyLimit;
    use axum::middleware::{from_fn, from_fn_with_state};
    use axum::routing::{get, post};
    use axum::Router;
    use leptos::logging::log;
    use leptos::prelude::*;
    use leptos_axum::{generate_route_list, LeptosRoutes};
    use roder::app::{set_asset_version, shell, App};
    use roder::server::{api, build_state, handlers};

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,roder=debug".into()),
        )
        .init();

    let conf = get_configuration(None).unwrap();
    let addr = conf.leptos_options.site_addr;
    let leptos_options = conf.leptos_options.clone();
    let routes = generate_route_list(App);

    let state = match build_state(conf.leptos_options).await {
        Ok(state) => state,
        Err(e) => {
            tracing::error!("startup failed: {e}");
            std::process::exit(1);
        }
    };
    set_asset_version(state.asset_version.to_string());

    let peer_listener = if let Some(ha) = state.ha.as_ref() {
        let address = std::net::SocketAddr::from(([0, 0, 0, 0], ha.peer_listener_port()));
        match tokio::net::TcpListener::bind(address).await {
            Ok(listener) => Some(listener),
            Err(error) => {
                tracing::error!(%address, "failed to bind peer mTLS listener: {error}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    // App pages + private API, gated behind a valid session.
    let protected = Router::new()
        .route("/api/me", get(handlers::me))
        .route("/api/health", get(api::health))
        .route("/api/overview", get(api::overview))
        .route("/api/features", get(api::features))
        .route("/api/talos/node", get(api::talos_node))
        .route("/api/talos/dmesg", get(api::talos_dmesg))
        .route("/api/talos/config-diff", get(api::talos_config_diff))
        .route("/api/resources", get(api::resources))
        .route("/api/namespaces", get(api::namespaces))
        .route("/api/detail", get(api::detail))
        .route("/api/resource-tree", get(api::resource_tree))
        .route("/api/watch", get(api::watch))
        .route("/api/watch-multi", get(api::watch_multi))
        .route("/api/permissions", get(api::permissions))
        .route("/api/access-review", get(api::access_review))
        .route("/api/logs", get(api::logs))
        .route("/api/metrics", get(api::metrics_history))
        .route("/api/alerts", get(api::alerts))
        .route("/api/recommendations", get(api::recommendations))
        .route("/api/alerts/silences", post(api::silence_alert))
        .route("/api/action", post(api::action))
        .route("/api/drain-active", get(api::active_drain))
        .route("/api/drain-progress", get(api::drain_progress))
        .route("/api/exec", get(api::exec_ws))
        .route("/api/files", get(api::list_files).post(api::create_file))
        .route("/api/file", get(api::read_file).post(api::write_file))
        .route("/api/file/download", get(api::download_file))
        .route(
            "/api/file/upload",
            post(api::upload_file).layer(DefaultBodyLimit::max(23 * 1024 * 1024)),
        )
        .route("/api/file/delete", post(api::delete_file))
        .route("/api/debug-shell", post(api::debug_shell))
        .route("/api/node-shell", post(api::node_shell_create))
        .route("/terminal", get(api::terminal_page))
        .route("/terminal/xterm.css", get(api::terminal_xterm_css))
        .route("/terminal/xterm.js", get(api::terminal_xterm_js))
        .route(
            "/terminal/xterm-addon-fit.js",
            get(api::terminal_xterm_addon_fit_js),
        )
        .leptos_routes(&state, routes, {
            let leptos_options = leptos_options.clone();
            move || shell(leptos_options.clone())
        })
        .route_layer(from_fn_with_state(state.clone(), handlers::require_auth));

    let peer_app = Router::new()
        .route("/api/action", post(api::action))
        .route("/api/drain-active", get(api::active_drain))
        .route("/api/drain-progress", get(api::drain_progress))
        .route_layer(from_fn_with_state(state.clone(), handlers::require_auth))
        .route_layer(from_fn(handlers::require_peer_request))
        .with_state(state.clone());

    let app = Router::new()
        // Public endpoints.
        .route("/health", get(handlers::health))
        .route("/auth/login", get(handlers::login))
        .route("/auth/callback", get(handlers::callback))
        .route("/auth/logout", get(handlers::logout))
        .merge(protected)
        // Static assets (incl. the wasm/css the login page needs) + SSR 404.
        .fallback(leptos_axum::file_and_error_handler::<
            roder::server::AppState,
            _,
        >(shell))
        .layer(from_fn_with_state(
            state.clone(),
            handlers::security_headers,
        ))
        .layer(from_fn(handlers::reject_peer_headers))
        .with_state(state.clone());

    log!("roder listening on http://{addr}");

    // Shutdown coordination: when SIGTERM arrives (K8s pod termination), cancel
    // all background tasks (informers, metrics refresh, CRD watch) and drain
    // in-flight HTTP requests gracefully instead of waiting for SIGKILL.
    // Required because this binary is PID 1 in the container — Linux ignores
    // SIGTERM for PID 1 unless an explicit handler is registered.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let peer_task = peer_listener.map(|listener| {
        let ha = state
            .ha
            .as_ref()
            .expect("HA state exists for peer listener");
        tracing::info!(
            port = ha.peer_listener_port(),
            "Roder peer mTLS listener ready"
        );
        tokio::spawn(serve_peer(
            listener,
            ha.server_config.clone(),
            peer_app,
            shutdown_rx,
        ))
    });
    let shutdown = async move {
        let sigterm = tokio::signal::unix::SignalKind::terminate();
        tokio::signal::unix::signal(sigterm).unwrap().recv().await;
        tracing::info!("SIGTERM received — shutting down");
        let _ = shutdown_tx.send(true);
        // Drop all per-user backends (informers + watchers) so long-lived SSE
        // connections can drain; the runtime will cancel remaining tasks on
        // `main` exit.
        state.backends.clear().await;
    };

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(shutdown)
        .await
        .unwrap();
    if let Some(peer_task) = peer_task {
        let _ = peer_task.await;
    }
}

// When building the wasm (hydrate) binary target, `main` is a no-op: the entry
// point is the `hydrate()` function exported from the library.
#[cfg(not(feature = "ssr"))]
fn main() {}
