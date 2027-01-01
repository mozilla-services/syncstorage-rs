//! Main application server

use std::{
    convert::Infallible, future::Future, num::NonZeroUsize, pin::Pin, sync::Arc, time::Duration,
};

use actix_cors::Cors;
use actix_web::{
    App, FromRequest, HttpRequest, HttpResponse, HttpServer,
    dev::{self, Payload},
    http::StatusCode,
    http::{Method, header::LOCATION},
    middleware::{ErrorHandlers, from_fn},
    web::{self, Data},
};
use cadence::{Gauged, StatsdClient};
use futures::future::{self, Ready};
use glean::server_events::GleanEventsLogger;
use google_cloud_storage::client::{Storage, StorageControl};
use http::Uri;
use tokio::{sync::RwLock, time};
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use syncserver_common::{
    BlockingThreadpool, BlockingThreadpoolMetrics, Metrics, Taggable,
    middleware::{request_metrics::request_metrics, sentry::SentryWrapper},
};
use syncserver_db_common::GetPoolStatus;
use syncserver_settings::Settings;
use syncstorage_db::{DbError, DbPool, DbPoolImpl};
use syncstorage_settings::{Deadman, ServerLimits};

use crate::{
    error::ApiError,
    tokenserver,
    web::{
        handlers, middleware,
        payload_offload::{build_client, build_control_client},
    },
};

pub use syncserver_settings::COLLECTION_ID_REGEX;
pub const BSO_ID_REGEX: &str = r"[ -~]{1,64}";
pub const SYNC_DOCS_URL: &str =
    "https://mozilla-services.readthedocs.io/en/latest/storage/apis-1.5.html";
pub const TOKENSERVER_DOCS_URL: &str =
    "https://mozilla-services.readthedocs.io/en/latest/token/apis.html";
const MYSQL_UID_REGEX: &str = r"[0-9]{1,10}";
const SYNC_VERSION_PATH: &str = "1.5";

/// Four segments deliberately. A three segment path such as
/// `/1.0/users/{fxa_uid}` would be matched by `/1.0/{application}/{version}`.
/// `fxa_uid` mirrors FxA's own uid validator: exactly 32 hex characters
/// (fxa-auth-server `lib/routes/validators.js`).
pub const FXA_DELETE_DATA_PATH: &str = r"/1.0/users/{fxa_uid:[0-9a-fA-F]{32}}/storage";

#[cfg(test)]
mod test;
pub mod user_agent;

/// This is the global HTTP state object that will be made available to all
/// HTTP API calls.
pub struct ServerState {
    pub db_pool: Box<dyn DbPool<Error = DbError>>,

    /// Server-enforced limits for request payloads.
    pub limits: Arc<ServerLimits>,

    /// limits rendered as JSON
    pub limits_json: String,

    /// Metric reporting
    pub metrics: Arc<StatsdClient>,

    pub port: u16,

    pub quota_enabled: bool,

    pub require_collection_delete_confirmation: bool,

    pub deadman: Arc<RwLock<Deadman>>,

    /// Glean metrics logger.
    pub glean_logger: Arc<GleanEventsLogger>,

    pub glean_enabled: bool,

    /// Optional Google Cloud Storage bucket for off-loading BSO payloads.
    pub gcs_payload_bucket: Option<String>,

    /// Collections whose BSO payloads are off-loaded to GCS.
    pub gcs_payload_offload_collections: Arc<Vec<String>>,

    /// Prefix for off-loaded GCS object names.
    pub gcs_payload_prefix: Arc<String>,

    /// Shared GCS client built at startup. `None` when GCS off-load is disabled.
    pub gcs_client: Option<Storage>,

    /// Shared GCS control-plane client built at startup.  `None` when GCS off-load is disabled.
    pub gcs_control_client: Option<StorageControl>,

    /// Maximum GCS uploads/downloads to run concurrently.
    pub gcs_payload_max_concurrency: NonZeroUsize,
}

impl ServerState {
    /// Shared GCS client to use when [`crate::web::payload_offload::offload_bucket`] returns Some
    /// bucket.
    pub fn gcs_client(&self) -> Result<&Storage, ApiError> {
        self.gcs_client
            .as_ref()
            .ok_or_else(|| ApiError::internal("GCS off-load enabled but client not initialized"))
    }

    /// Shared GCS control-plane client.  Available when GCS off-load is enabled.
    pub fn gcs_control_client(&self) -> Result<&StorageControl, ApiError> {
        self.gcs_control_client.as_ref().ok_or_else(|| {
            ApiError::internal("GCS off-load enabled but control client not initialized")
        })
    }
}

/// This is a state holding data about the reverse proxy configuration.
/// This state object will be made available to all HTTP API calls.
pub struct ReverseProxyState {
    /// public facing URL of the server
    pub public_url: Option<String>,
}

impl ReverseProxyState {
    pub fn from_settings(settings: &Settings) -> ReverseProxyState {
        ReverseProxyState {
            public_url: settings.public_url.clone(),
        }
    }

    pub fn get_webroot(&self) -> String {
        match &self.public_url {
            None => "".to_owned(),
            Some(url) => match url.parse::<Uri>() {
                Err(_) => "".to_owned(),
                Ok(uri) => uri.path().to_owned(),
            },
        }
    }
}

pub fn cfg_path(path: &str) -> String {
    let path = path
        .replace(
            "{collection}",
            &format!("{{collection:{}}}", COLLECTION_ID_REGEX),
        )
        .replace("{bso}", &format!("{{bso:{}}}", BSO_ID_REGEX));
    format!("/{}/{{uid:{}}}{}", SYNC_VERSION_PATH, MYSQL_UID_REGEX, path)
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Syncstorage-rs API",
        version = env!("CARGO_PKG_VERSION"),
        description = "OpenAPI documentation for Syncstorage and Tokenserver endpoints."
    ),
    servers(
        (url = "https://stage-tokenserver.sync.nonprod.webservices.mozgcp.net", description = "Tokenserver Stage"),
        (url = "https://prod-tokenserver.sync.prod.webservices.mozgcp.net", description = "Tokenserver Production"),
        (url = "https://sync-us-west1-g.sync.services.allizom.org", description = "Syncstorage - US West Stage"),
        (url = "https://sync-1-us-west1-g.sync.services.mozilla.com", description = "Syncstorage - US West Prod"),
    ),
    paths(
        // Syncstorage general info endpoints.
        // APIs in this section provide high-level interactions with the user’s data store as a whole.
        crate::web::handlers::get_collections,
        crate::web::handlers::get_collection_counts,
        crate::web::handlers::get_collection_usage,
        crate::web::handlers::get_configuration,
        crate::web::handlers::get_quota,
        crate::web::handlers::delete_all,
        // Syncstorage storage endpoints.
        // APIs in this section provide a mechanism for interacting with a single collection.
        crate::web::handlers::get_collection,
        crate::web::handlers::post_collection,
        crate::web::handlers::delete_collection,
        crate::web::handlers::get_bso,
        crate::web::handlers::put_bso,
        crate::web::handlers::delete_bso,
        // Dockerflow endpoints
        crate::web::handlers::heartbeat,
        crate::web::handlers::lbheartbeat,
        // Tokenserver endpoints
        crate::tokenserver::handlers::get_tokenserver_result,
        crate::tokenserver::handlers::heartbeat,
    ),
    components(
        schemas(crate::tokenserver::handlers::TokenserverResult)
    ),
    tags(
        (name = "syncstorage", description = "Syncstorage endpoints for Firefox Sync data storage"),
        (name = "tokenserver", description = "Tokenserver endpoints for Sync node allocation and authentication"),
        (name = "dockerflow", description = "Service health and version endpoints")
    )
)]
pub struct ApiDoc;

/// The administrative API, documented separately from [`ApiDoc`].
///
/// These routes are not part of the client-facing Sync protocol: they are
/// called by FxA on a user's behalf.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "Syncstorage-rs Administrative API",
        version = env!("CARGO_PKG_VERSION"),
        description = "OpenAPI documentation for the administrative Tokenserver endpoints \
                       called by the FxA Service. These are not end-user endpoints."
    ),
    servers(
        (url = "https://stage-tokenserver.sync.nonprod.webservices.mozgcp.net", description = "Tokenserver Stage"),
        (url = "https://prod-tokenserver.sync.prod.webservices.mozgcp.net", description = "Tokenserver Production"),
    ),
    paths(
        crate::tokenserver::handlers::handle_fxa_events,
        crate::tokenserver::handlers::delete_user_syncstorage_data,
    ),
    components(
        schemas(crate::tokenserver::handlers::DeleteUserDataResult)
    ),
    tags(
        (name = "tokenserver-admin", description = "Administrative Tokenserver endpoints called by FxA Server")
    )
)]
pub struct AdminApiDoc;

pub struct Server;

#[macro_export]
macro_rules! build_app {
    ($reverse_proxy_state: expr, $syncstorage_state: expr, $tokenserver_state: expr, $secrets: expr, $cors: expr, $metrics: expr) => {
        App::new()
            .configure(|cfg| {
                cfg.app_data(Data::new($syncstorage_state));

                if let Some(tokenserver_state) = $tokenserver_state {
                    let state = tokenserver_state.clone();
                    cfg.app_data(Data::new(state));
                }
            })
            .app_data(Data::new($secrets))
            .app_data(Data::new($reverse_proxy_state))
            // Middleware is applied LIFO
            // These will wrap all outbound responses with matching status codes.
            .wrap(ErrorHandlers::new().handler(StatusCode::NOT_FOUND, ApiError::render_404))
            // These are our wrappers
            // Both error types: this App mounts syncstorage *and* potentially
            // tokenserver handlers.
            .wrap(
                SentryWrapper::<ApiError, tokenserver_common::TokenserverError>::new(
                    $metrics.clone(),
                )
                // Tokenserver errors keep tokenserver's statsd prefix, as in the
                // Tokenserver-only service
                .with_second_metrics(
                    $tokenserver_state
                        .as_ref()
                        .map(|s: &tokenserver::ServerState| s.metrics.clone()),
                ),
            )
            .wrap_fn(middleware::weave::set_weave_timestamp)
            .wrap_fn(tokenserver::logging::handle_request_log_line)
            .wrap_fn(middleware::rejectua::reject_user_agent)
            .wrap($cors)
            // Outermost, so every request is timed end to end regardless of
            // which middleware or handler answers it. Tagged with the matched
            // route pattern, method and status.
            .wrap(from_fn(request_metrics($metrics.clone())))
            .service(
                web::resource(&cfg_path("/info/collections"))
                    .route(web::get().to(handlers::get_collections)),
            )
            .service(
                web::resource(&cfg_path("/info/collection_counts"))
                    .route(web::get().to(handlers::get_collection_counts)),
            )
            .service(
                web::resource(&cfg_path("/info/collection_usage"))
                    .route(web::get().to(handlers::get_collection_usage)),
            )
            .service(
                web::resource(&cfg_path("/info/configuration"))
                    .route(web::get().to(handlers::get_configuration)),
            )
            .service(
                web::resource(&cfg_path("/info/quota")).route(web::get().to(handlers::get_quota)),
            )
            .service(web::resource(&cfg_path("")).route(web::delete().to(handlers::delete_all)))
            .service(
                web::resource(&cfg_path("/storage")).route(web::delete().to(handlers::delete_all)),
            )
            .service(
                // No `PayloadConfig`/`JsonConfig` here: the body extractors
                // read the payload themselves and hold it to the collection's
                // own `max_request_bytes`. Anything added later that reads the
                // body via `String`/`Bytes`/`Json` would fall back to actix's
                // 256kB default, so give it a limit of its own.
                web::resource(&cfg_path("/storage/{collection}"))
                    .route(web::delete().to(handlers::delete_collection))
                    .route(web::get().to(handlers::get_collection))
                    .route(web::post().to(handlers::post_collection)),
            )
            .service(
                web::resource(&cfg_path("/storage/{collection}/{bso}"))
                    .route(web::delete().to(handlers::delete_bso))
                    .route(web::get().to(handlers::get_bso))
                    .route(web::put().to(handlers::put_bso)),
            )
            // Tokenserver
            // Only expose the endpoints when Tokenserver is enabled.
            .configure(|cfg| {
                if let Some(tokenserver_state) = $tokenserver_state.as_ref() {
                    let tokenserver_state: &tokenserver::ServerState = tokenserver_state;

                    cfg.service(
                        web::resource("/1.0/{application}/{version}")
                            .route(web::get().to(tokenserver::handlers::get_tokenserver_result)),
                    );

                    if tokenserver_state.fxa_webhook_enabled {
                        cfg.service(
                            web::resource("/1.0/webhooks/fxa/events")
                                .route(web::post().to(tokenserver::handlers::handle_fxa_events)),
                        );
                    }

                    if tokenserver_state.fxa_delete_data_enabled {
                        cfg.service(web::resource($crate::server::FXA_DELETE_DATA_PATH).route(
                            web::delete().to(tokenserver::handlers::delete_user_syncstorage_data),
                        ));
                    }
                }
            })
            // Dockerflow
            // Remember to update .::web::middleware::DOCKER_FLOW_ENDPOINTS
            // when applying changes to endpoint names.
            .service(web::resource("/__heartbeat__").route(web::get().to(handlers::heartbeat)))
            .service(web::resource("/__lbheartbeat__").route(web::get().to(
                handlers::lbheartbeat, /*
                                           |_: HttpRequest| {
                                           // used by the load balancers, just return OK.
                                           HttpResponse::Ok()
                                               .content_type("application/json")
                                               .body("{}")
                                       }
                                       */
            )))
            .service(
                web::resource("/__version__").route(web::get().to(|_: HttpRequest| async {
                    // return the contents of the version.json file created by circleci
                    // and stored in the docker root
                    HttpResponse::Ok()
                        .content_type("application/json")
                        .body(include_str!("../../../version.json"))
                })),
            )
            .service(web::resource("/__error__").route(web::get().to(handlers::test_error)))
            .service(
                web::resource("/").route(web::get().to(|_: HttpRequest| async {
                    HttpResponse::Found()
                        .insert_header((LOCATION, SYNC_DOCS_URL))
                        .finish()
                })),
            )
            // OpenAPI (utoipa) + Swagger UI (utoipa-swagger-ui)
            .service(
                web::resource("/api-doc/openapi.json")
                    .route(web::get().to(|| async { HttpResponse::Ok().json(ApiDoc::openapi()) })),
            )
            .service(
                SwaggerUi::new("/swagger-ui/{_:.*}")
                    .url("/api-doc/openapi.json", ApiDoc::openapi()),
            )
            // The administrative API is documented separately so the main doc
            // only describes routes a Sync client may call.
            .service(
                web::resource("/api-doc/admin-openapi.json").route(
                    web::get().to(|| async { HttpResponse::Ok().json(AdminApiDoc::openapi()) }),
                ),
            )
            .service(
                SwaggerUi::new("/admin/swagger-ui/{_:.*}")
                    .url("/api-doc/admin-openapi.json", AdminApiDoc::openapi()),
            )
    };
}

#[macro_export]
macro_rules! build_app_without_syncstorage {
    ($reverse_proxy_state: expr, $state: expr, $secrets: expr, $cors: expr, $metrics: expr) => {{
        let fxa_webhook_enabled = $state.fxa_webhook_enabled;
        let fxa_delete_data_enabled = $state.fxa_delete_data_enabled;
        App::new()
            .app_data(Data::new($state))
            .app_data(Data::new($secrets))
            .app_data(Data::new($reverse_proxy_state))
            // Middleware is applied LIFO
            // These will wrap all outbound responses with matching status codes.
            .wrap(ErrorHandlers::new().handler(StatusCode::NOT_FOUND, ApiError::render_404))
            .wrap(SentryWrapper::<tokenserver_common::TokenserverError>::new(
                $metrics.clone(),
            ))
            // These are our wrappers
            .wrap_fn(tokenserver::logging::handle_request_log_line)
            .wrap_fn(middleware::rejectua::reject_user_agent)
            // Followed by the "official middleware" so they run first.
            // actix is getting increasingly tighter about CORS headers. Our server is
            // not a huge risk but does deliver XHR JSON content.
            // For now, let's be permissive and use NGINX (the wrapping server)
            // for finer grained specification.
            .wrap($cors)
            // Outermost, so every request is timed end to end regardless of
            // which middleware or handler answers it. Tagged with the matched
            // route pattern, method and status.
            .wrap(from_fn(request_metrics($metrics.clone())))
            .service(
                web::resource("/1.0/{application}/{version}")
                    .route(web::get().to(tokenserver::handlers::get_tokenserver_result)),
            )
            .configure(move |cfg| {
                if fxa_webhook_enabled {
                    cfg.service(
                        web::resource("/1.0/webhooks/fxa/events")
                            .route(web::post().to(tokenserver::handlers::handle_fxa_events)),
                    );
                }

                if fxa_delete_data_enabled {
                    cfg.service(web::resource($crate::server::FXA_DELETE_DATA_PATH).route(
                        web::delete().to(tokenserver::handlers::delete_user_syncstorage_data),
                    ));
                }
            })
            // Dockerflow
            // Remember to update .::web::middleware::DOCKER_FLOW_ENDPOINTS
            // when applying changes to endpoint names.
            .service(
                web::resource("/__heartbeat__")
                    .route(web::get().to(tokenserver::handlers::heartbeat)),
            )
            .service(web::resource("/__lbheartbeat__").route(web::get().to(
                |_: HttpRequest| async {
                    // used by the load balancers, just return OK.
                    HttpResponse::Ok()
                        .content_type("application/json")
                        .body("{}")
                },
            )))
            .service(
                web::resource("/__version__").route(web::get().to(|_: HttpRequest| async {
                    // return the contents of the version.json file created by circleci
                    // and stored in the docker root
                    HttpResponse::Ok()
                        .content_type("application/json")
                        .body(include_str!("../../../version.json"))
                })),
            )
            .service(
                web::resource("/__error__").route(web::get().to(tokenserver::handlers::test_error)),
            )
            .service(
                web::resource("/").route(web::get().to(|_: HttpRequest| async {
                    HttpResponse::Found()
                        .insert_header((LOCATION, TOKENSERVER_DOCS_URL))
                        .finish()
                })),
            )
            // OpenAPI (utoipa) + Swagger UI (utoipa-swagger-ui)
            .service(
                web::resource("/api-doc/openapi.json")
                    .route(web::get().to(|| async { HttpResponse::Ok().json(ApiDoc::openapi()) })),
            )
            .service(
                SwaggerUi::new("/swagger-ui/{_:.*}")
                    .url("/api-doc/openapi.json", ApiDoc::openapi()),
            )
            // The administrative API is documented separately so the main doc
            // only describes routes a Sync client may call.
            .service(
                web::resource("/api-doc/admin-openapi.json").route(
                    web::get().to(|| async { HttpResponse::Ok().json(AdminApiDoc::openapi()) }),
                ),
            )
            .service(
                SwaggerUi::new("/admin/swagger-ui/{_:.*}")
                    .url("/api-doc/admin-openapi.json", AdminApiDoc::openapi()),
            )
    }};
}

impl Server {
    pub async fn with_settings(
        settings: Settings,
    ) -> Result<(dev::Server, Option<LastSeenDrain>), ApiError> {
        let settings_copy = settings.clone();
        let metrics = syncserver_common::metrics_from_opts(
            &settings.syncstorage.statsd_label,
            settings.statsd_host.as_deref(),
            settings.statsd_port,
        )?;
        let host = settings.host.clone();
        let port = settings.port;
        let deadman = Arc::new(RwLock::new(Deadman::from(&settings.syncstorage)));
        let blocking_threadpool = Arc::new(BlockingThreadpool::new(
            settings.worker_max_blocking_threads,
        ));
        let mut db_pool = DbPoolImpl::new(
            &settings.syncstorage,
            &Metrics::from(&metrics),
            blocking_threadpool.clone(),
        )?;
        db_pool.init().await?;
        // Spawns sweeper that calls Deadpool `retain` method, clearing unused connections.
        db_pool.spawn_sweeper(Duration::from_secs(
            settings
                .syncstorage
                .database_pool_sweeper_task_interval
                .into(),
        ));
        let require_collection_delete_confirmation =
            settings.syncstorage.require_collection_delete_confirmation;
        let glean_logger = Arc::new(GleanEventsLogger {
            // app_id corresponds to probe-scraper entry.
            // https://github.com/mozilla/probe-scraper/blob/main/repositories.yaml
            app_id: "syncstorage".to_owned(),
            app_display_version: env!("CARGO_PKG_VERSION").to_owned(),
            app_channel: settings.environment.clone(),
        });
        let glean_enabled = settings.syncstorage.glean_enabled;
        // TODO(STOR-650): gate this behind the spanner build feature so
        // non-spanner builds can't carry offload config at all. Startup
        // validation (STOR-627) rejects it at runtime in the meantime.
        let gcs_payload_bucket = settings.syncstorage.gcs_payload_bucket.clone();
        let gcs_payload_offload_collections =
            Arc::new(settings.syncstorage.gcs_payload_offload_collections.clone());
        let gcs_payload_prefix = Arc::new(settings.syncstorage.gcs_payload_prefix.clone());
        let gcs_payload_max_concurrency = settings.syncstorage.gcs_payload_max_concurrency;
        let (gcs_client, gcs_control_client) = if gcs_payload_bucket.is_some() {
            let endpoint = settings.syncstorage.gcs_endpoint.as_deref();
            #[cfg(not(debug_assertions))]
            if let Some(endpoint) = endpoint {
                warn!("GCS endpoint override used in release: {}", endpoint);
            }
            (
                Some(build_client(endpoint).await?),
                Some(build_control_client(endpoint).await?),
            )
        } else {
            (None, None)
        };
        let worker_thread_count =
            calculate_worker_max_blocking_threads(settings.worker_max_blocking_threads);
        let limits = Arc::new(settings.syncstorage.limits);
        let limits_json = build_limits_json(&limits);
        let secrets = Arc::new(settings.master_secret);
        let quota_enabled = settings.syncstorage.enable_quota;
        let actix_keep_alive = settings.actix_keep_alive;
        let (tokenserver_state, last_seen_drain) = if settings.tokenserver.enabled {
            let mut state = tokenserver::ServerState::from_settings(
                &settings.tokenserver,
                syncserver_common::metrics_from_opts(
                    &settings.tokenserver.statsd_label,
                    settings.statsd_host.as_deref(),
                    settings.statsd_port,
                )?,
                blocking_threadpool.clone(),
            )?;
            state.init().await;
            let last_seen_drain = start_last_seen(&settings.tokenserver, &mut state)?;

            // Syncstorage and Tokenserver run as a single service: report the Tokenserver
            // pool with the Tokenserver statsd label, as the Tokenserver-only service does.
            spawn_metric_periodic_reporter(
                Duration::from_secs(10),
                state.metrics.clone(),
                state.db_pool.clone(),
                blocking_threadpool.clone(),
                settings.include_hostname_tag,
            )?;

            (Some(state), last_seen_drain)
        } else {
            (None, None)
        };
        spawn_metric_periodic_reporter(
            Duration::from_secs(10),
            metrics.clone(),
            db_pool.clone(),
            blocking_threadpool,
            settings.include_hostname_tag,
        )?;

        let mut server = HttpServer::new(move || {
            let syncstorage_state = ServerState {
                db_pool: Box::new(db_pool.clone()),
                limits: Arc::clone(&limits),
                limits_json: limits_json.clone(),
                metrics: metrics.clone(),
                port,
                quota_enabled,
                require_collection_delete_confirmation,
                deadman: Arc::clone(&deadman),
                glean_logger: Arc::clone(&glean_logger),
                glean_enabled,
                gcs_payload_bucket: gcs_payload_bucket.clone(),
                gcs_payload_offload_collections: Arc::clone(&gcs_payload_offload_collections),
                gcs_payload_prefix: Arc::clone(&gcs_payload_prefix),
                gcs_client: gcs_client.clone(),
                gcs_control_client: gcs_control_client.clone(),
                gcs_payload_max_concurrency,
            };

            build_app!(
                ReverseProxyState::from_settings(&settings_copy),
                syncstorage_state,
                tokenserver_state.clone(),
                Arc::clone(&secrets),
                build_cors(&settings_copy),
                metrics.clone()
            )
        });

        if let Some(keep_alive) = actix_keep_alive {
            server = server.keep_alive(Duration::from_secs(keep_alive as u64));
        }

        let server = server
            .worker_max_blocking_threads(worker_thread_count)
            .bind(format!("{}:{}", host, port))
            .expect("Could not get Server in Server::with_settings")
            .run();
        Ok((server, last_seen_drain))
    }

    pub async fn tokenserver_only_with_settings(
        settings: Settings,
    ) -> Result<(dev::Server, Option<LastSeenDrain>), ApiError> {
        let settings_copy = settings.clone();

        let host = settings.host.clone();
        let port = settings.port;
        let secrets = Arc::new(settings.master_secret.clone());
        // Adjust the thread count to include FxA blocking threads.
        let thread_count = settings.worker_max_blocking_threads
            + settings
                .tokenserver
                .additional_blocking_threads_for_fxa_requests
                .unwrap_or(0) as usize;
        let blocking_threadpool = Arc::new(BlockingThreadpool::new(thread_count));
        let worker_thread_count = calculate_worker_max_blocking_threads(thread_count);
        let mut tokenserver_state = tokenserver::ServerState::from_settings(
            &settings.tokenserver,
            syncserver_common::metrics_from_opts(
                &settings.tokenserver.statsd_label,
                settings.statsd_host.as_deref(),
                settings.statsd_port,
            )?,
            blocking_threadpool.clone(),
        )?;
        tokenserver_state.init().await;
        let last_seen_drain = start_last_seen(&settings.tokenserver, &mut tokenserver_state)?;

        spawn_metric_periodic_reporter(
            Duration::from_secs(10),
            tokenserver_state.metrics.clone(),
            tokenserver_state.db_pool.clone(),
            blocking_threadpool,
            settings.include_hostname_tag,
        )?;

        let server = HttpServer::new(move || {
            build_app_without_syncstorage!(
                ReverseProxyState::from_settings(&settings_copy),
                tokenserver_state.clone(),
                Arc::clone(&secrets),
                build_cors(&settings_copy),
                tokenserver_state.metrics.clone()
            )
        });

        let server = server
            .worker_max_blocking_threads(worker_thread_count)
            .bind(format!("{}:{}", host, port))
            .expect("Could not get Server in Server::with_settings")
            .run();
        Ok((server, last_seen_drain))
    }
}

/// Drains last-seen uploads and logs after the server stops. Returns the deadline for
/// final logger cleanup in `main`.
pub type LastSeenDrain = Pin<Box<dyn Future<Output = std::time::Instant> + Send>>;

/// Starts last-seen collection and the upload coordinator when enabled. A SIGTERM/SIGINT
/// listener starts the shutdown budget, which includes actix's 30-second request drain.
#[cfg(feature = "last_seen")]
fn start_last_seen(
    settings: &tokenserver_settings::Settings,
    state: &mut tokenserver::ServerState,
) -> Result<Option<LastSeenDrain>, ApiError> {
    use tokenserver::last_seen::{
        Collector, Coordinator, RowLog, Shutdown, Uploader, finish_shutdown,
    };
    use tokio::signal::unix::{SignalKind, signal};

    if !settings.last_seen_enabled {
        return Ok(None);
    }
    // Validated at startup by `syncserver_settings::Settings::validate`.
    let staging_table = settings
        .last_seen_staging_table
        .as_deref()
        .unwrap_or_default();
    let metrics = Arc::clone(&state.metrics);
    let collector = Arc::new(Collector::new(Arc::clone(&metrics)));
    let row_log = RowLog::spawn(crate::logging::row_write_failures(), None)?;
    let uploader = Arc::new(Uploader::new(
        staging_table,
        row_log.clone(),
        Arc::clone(&metrics),
    )?);
    let shutdown = Arc::new(Shutdown::default());
    let coordinator = Coordinator::new(
        Arc::clone(&collector),
        uploader,
        row_log.clone(),
        settings.last_seen_max_concurrent_flushes,
        Arc::clone(&shutdown),
        metrics,
    );

    // Created here so that a failure stops startup instead of disabling shutdown handling.
    let signal_error = |e: std::io::Error| {
        crate::error::ApiErrorKind::Internal(format!("Last-seen signal handler: {e}"))
    };
    let mut terminate = signal(SignalKind::terminate()).map_err(signal_error)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(signal_error)?;
    let signaled = Arc::clone(&shutdown);
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        signaled.begin();
    });
    let coordinator = tokio::spawn(coordinator.run());

    state.last_seen = Some(collector);
    Ok(Some(Box::pin(async move {
        finish_shutdown(&shutdown, coordinator, &row_log).await
    })))
}

/// Builds without the `last_seen` Cargo feature do not start collection.
#[cfg(not(feature = "last_seen"))]
fn start_last_seen(
    _settings: &tokenserver_settings::Settings,
    _state: &mut tokenserver::ServerState,
) -> Result<Option<LastSeenDrain>, ApiError> {
    Ok(None)
}

fn calculate_worker_max_blocking_threads(count: usize) -> usize {
    let parallelism = std::thread::available_parallelism().map_or(2, NonZeroUsize::get);
    std::cmp::max(count / parallelism, 1)
}

/// Serializes `ServerLimits`, then injects a `collections` section for any overrides.
pub(crate) fn build_limits_json(limits: &ServerLimits) -> String {
    let mut value = serde_json::to_value(limits).expect("ServerLimits failed to serialize");
    if !limits.collections.is_empty()
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert(
            "collections".to_owned(),
            serde_json::to_value(&limits.collections)
                .expect("collection overrides failed to serialize"),
        );
    }
    serde_json::to_string(&value).expect("ServerLimits failed to serialize")
}

fn build_cors(settings: &Settings) -> Cors {
    // Followed by the "official middleware" so they run first.
    // actix is getting increasingly tighter about CORS headers. Our server is
    // not a huge risk but does deliver XHR JSON content.
    // For now, let's be permissive and use NGINX (the wrapping server)
    // for finer grained specification.
    let mut cors = Cors::default();

    if let Some(allowed_methods) = &settings.cors_allowed_methods {
        let mut methods = vec![];
        for method_string in allowed_methods {
            let method = Method::from_bytes(method_string.as_bytes()).unwrap();
            methods.push(method);
        }
        cors = cors.allowed_methods(methods);
    }
    if let Some(allowed_headers) = &settings.cors_allowed_headers {
        cors = cors.allowed_headers(allowed_headers);
    }

    if let Some(max_age) = &settings.cors_max_age {
        cors = cors.max_age(*max_age);
    }

    // explicitly set the CORS allow origin, since Default does not
    // appear to set the `allow-origins: *` header.
    if let Some(ref origin) = settings.cors_allowed_origin {
        if origin == "*" {
            cors = cors.allow_any_origin();
        } else {
            cors = cors.allowed_origin(origin);
        }
    }

    cors
}

pub struct MetricsWrapper(pub Metrics);

impl FromRequest for MetricsWrapper {
    type Error = Infallible;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let client = {
            let syncstorage_metrics = req
                .app_data::<Data<ServerState>>()
                .map(|state| state.metrics.clone());
            let tokenserver_metrics = req
                .app_data::<Data<tokenserver::ServerState>>()
                .map(|state| state.metrics.clone());

            syncstorage_metrics.or(tokenserver_metrics)
        };

        if client.is_none() {
            warn!("⚠️ metric error: No App State");
        }

        future::ok(MetricsWrapper(Metrics {
            client,
            tags: req.get_tags(),
            timer: None,
        }))
    }
}

/// Emit database pool and threadpool metrics periodically
fn spawn_metric_periodic_reporter<T: GetPoolStatus + Send + 'static>(
    interval: Duration,
    metrics: Arc<StatsdClient>,
    pool: T,
    blocking_threadpool: Arc<BlockingThreadpool>,
    include_hostname_tag: bool,
) -> Result<(), DbError> {
    let hostname = include_hostname_tag.then(crate::logging::hostname);

    tokio::spawn(async move {
        let send_gauge_with_maybe_hostname = |key, value| {
            let metric = metrics.gauge_with_tags(key, value);

            let metric = if let Some(hostname) = &hostname {
                metric.with_tag("hostname", hostname)
            } else {
                metric
            };

            metric.send();
        };

        loop {
            let deadpool::Status {
                size, available, ..
            } = pool.status();
            send_gauge_with_maybe_hostname(
                "storage.pool.connections.active",
                (size - available) as u64,
            );
            send_gauge_with_maybe_hostname("storage.pool.connections.idle", available as u64);

            let BlockingThreadpoolMetrics {
                queued_tasks,
                active_threads,
                max_idle_threads,
            } = blocking_threadpool.metrics();
            send_gauge_with_maybe_hostname("blocking_threadpool.queued", queued_tasks);
            send_gauge_with_maybe_hostname("blocking_threadpool.active", active_threads);
            send_gauge_with_maybe_hostname("blocking_threadpool.max_idle", max_idle_threads);
            send_gauge_with_maybe_hostname(
                "logging.dropped_lines",
                crate::logging::dropped_lines(),
            );

            time::sleep(interval).await;
        }
    });

    Ok(())
}
