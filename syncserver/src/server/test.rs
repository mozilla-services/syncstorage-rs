use std::{collections::HashMap, env, str::FromStr};

use actix_web::{
    dev::Service,
    http::{
        self,
        header::{HeaderName, HeaderValue},
    },
    test,
    web::Bytes,
};
use base64::{Engine, engine};
use cadence::SpyMetricSink;
use chrono::offset::Utc;
use hawk::{self, Credentials, Key, RequestBuilder};
use hmac::{Hmac, KeyInit, Mac};
use http::StatusCode;
use httptest::{
    Expectation, Server,
    matchers::{all_of, contains, matches, request, url_decoded},
    responders::status_code,
};
use lazy_static::lazy_static;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::Sha256;
use syncserver_common::{self, X_LAST_MODIFIED};
use syncserver_settings::{Secrets, Settings};
use syncstorage_db::{
    DbPoolImpl, SyncTimestamp, params,
    results::{DeleteBso, GetBso, PutBso},
};
use syncstorage_settings::{CollectionLimitOverride, ServerLimits};

use super::*;
use crate::{
    build_app, tokenserver,
    web::{
        auth::HawkPayload,
        extractors::BsoBody,
        payload_offload::{build_client, build_control_client},
    },
};

lazy_static! {
    static ref SERVER_LIMITS: Arc<ServerLimits> = Arc::new(ServerLimits::default());
    static ref SECRETS: Arc<Secrets> =
        Arc::new(Secrets::new("foo").expect("Could not get Secrets in server/test.rs"));
    // Spanner commits test writes and keys users by fxa_uid, so a narrow range collides
    static ref RAND_UID: u64 = rand::random();
}

const TEST_HOST: &str = "localhost";
const TEST_PORT: u16 = 8080;

/// NOTE: these tests run w/ test_settings() which enables
/// database_use_test_transactions (transactions don't commit), so data won't
/// persist to the db between requests. This can be overridden per test via
/// customizing the settings
fn get_test_settings() -> Settings {
    let mut settings = Settings::test_settings();
    let treq = test::TestRequest::with_uri("/").to_http_request();
    let port = treq.uri().port_u16().unwrap_or(TEST_PORT);
    // Make sure that our poolsize is >= the
    let host = treq.uri().host().unwrap_or(TEST_HOST).to_owned();
    let pool_size = u32::from_str(
        std::env::var_os("RUST_TEST_THREADS")
            .unwrap_or_else(|| std::ffi::OsString::from("10"))
            .into_string()
            .expect("Could not get RUST_TEST_THREADS in get_test_settings")
            .as_str(),
    )
    .expect("Could not get pool_size in get_test_settings");
    check_database_url(&settings);
    settings.port = port;
    settings.host = host;
    settings.syncstorage.database_pool_max_size = pool_size + 1;
    settings
}

fn check_database_url(settings: &Settings) {
    if cfg!(feature = "mysql") && settings.syncstorage.uses_spanner() {
        panic!(
            "Invalid DSN specified for mysql feature, please correct: {}",
            settings.syncstorage.database_url
        )
    }
    if cfg!(feature = "spanner") && !&settings.syncstorage.uses_spanner() {
        panic!(
            "Invalid DSN specified for spanner feature, please correct: {}",
            settings.syncstorage.database_url
        )
    }
}

#[cfg(feature = "mysql")]
#[actix_rt::test]
#[should_panic(
    expected = "Invalid DSN specified for mysql feature, please correct: spanner://projects/p/instances/i/databases/d"
)]
async fn invalid_dsn_for_mysql_feature() {
    let mut settings = Settings::default();
    settings.syncstorage.database_url = "spanner://projects/p/instances/i/databases/d".to_owned();
    check_database_url(&settings);
}

#[cfg(feature = "spanner")]
#[actix_rt::test]
#[should_panic(
    expected = "Invalid DSN specified for spanner feature, please correct: mysql://sync:test@localhost/syncstorage"
)]
async fn invalid_dsn_for_spanner_feature() {
    let mut settings = Settings::default();
    settings.syncstorage.database_url = "mysql://sync:test@localhost/syncstorage".to_owned();
    check_database_url(&settings);
}

#[cfg(feature = "postgres")]
#[actix_rt::test]
async fn postgres_feature_builds_postgres_tokenserver_pool() {
    let settings = tokenserver_settings::Settings {
        database_url: "postgres://sync:test@localhost/tokenserver".to_owned(),
        ..Default::default()
    };
    tokenserver_db::pool_from_settings(&settings, &syncserver_common::Metrics::noop(), false)
        .expect("postgres build must include the postgres tokenserver backend");
}

async fn get_test_state(settings: &Settings) -> ServerState {
    let metrics = Arc::new(Metrics::sink());
    let blocking_threadpool = Arc::new(BlockingThreadpool::new(
        settings.worker_max_blocking_threads,
    ));
    let glean_logger = Arc::new(GleanEventsLogger {
        // app_id corresponds to probe-scraper entry.
        // https://github.com/mozilla/probe-scraper/blob/main/repositories.yaml
        app_id: "syncstorage".to_owned(),
        app_display_version: env!("CARGO_PKG_VERSION").to_owned(),
        app_channel: settings.environment.clone(),
    });

    let mut db_pool = Box::new(
        DbPoolImpl::new(
            &settings.syncstorage,
            &Metrics::from(&metrics),
            blocking_threadpool,
        )
        .expect("Could not get db_pool in get_test_state"),
    );
    db_pool
        .init()
        .await
        .expect("Could not init db_pool in get_test_state");

    ServerState {
        db_pool,
        limits: Arc::clone(&SERVER_LIMITS),
        limits_json: serde_json::to_string(&**SERVER_LIMITS).unwrap(),
        metrics,
        port: settings.port,
        quota_enabled: settings.syncstorage.enable_quota,
        require_collection_delete_confirmation: settings
            .syncstorage
            .require_collection_delete_confirmation,
        deadman: Arc::new(RwLock::new(Deadman::from(&settings.syncstorage))),
        glean_logger,
        glean_enabled: settings.syncstorage.glean_enabled,
        gcs_payload_bucket: settings.syncstorage.gcs_payload_bucket.clone(),
        gcs_payload_offload_collections: Arc::new(
            settings.syncstorage.gcs_payload_offload_collections.clone(),
        ),
        gcs_payload_prefix: Arc::new(settings.syncstorage.gcs_payload_prefix.clone()),
        gcs_client: match settings.syncstorage.gcs_payload_bucket {
            Some(_) => Some(
                build_client(settings.syncstorage.gcs_endpoint.as_deref())
                    .await
                    .expect("Could not build GCS client in get_test_state"),
            ),
            None => None,
        },
        gcs_control_client: match settings.syncstorage.gcs_payload_bucket {
            Some(_) => Some(
                build_control_client(settings.syncstorage.gcs_endpoint.as_deref())
                    .await
                    .expect("Could not build GCS control client in get_test_state"),
            ),
            None => None,
        },
        gcs_payload_max_concurrency: settings.syncstorage.gcs_payload_max_concurrency,
    }
}

macro_rules! init_app {
    () => {
        async {
            let settings = get_test_settings();
            init_app!(settings).await
        }
    };
    ($settings:expr) => {
        async {
            crate::logging::init_logging(false).unwrap();
            let state = get_test_state(&$settings).await;
            init_app!($settings, state).await
        }
    };
    ($settings:expr, $state:expr) => {
        async {
            let state = $state;
            let metrics = state.metrics.clone();
            test::init_service(build_app!(
                ReverseProxyState::from_settings(&$settings),
                state,
                None::<tokenserver::ServerState>,
                Arc::clone(&SECRETS),
                build_cors(&$settings),
                metrics
            ))
            .await
        }
    };
}

fn create_request(
    method: &http::Method,
    path: &str,
    headers: Option<HashMap<&'static str, String>>,
    payload: Option<serde_json::Value>,
    settings: Option<&Settings>,
) -> test::TestRequest {
    let test_settings = get_test_settings();
    let settings = settings.unwrap_or(&test_settings);
    let mut req = test::TestRequest::with_uri(path)
        .method(method.clone())
        .insert_header((
            "Authorization",
            create_hawk_header(
                method.as_str(),
                settings.port,
                &(ReverseProxyState::from_settings(settings).get_webroot() + path),
            ),
        ))
        .insert_header(("Accept", "application/json"))
        .insert_header((
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:72.0) Gecko/20100101 Firefox/72.0",
        ));
    if let Some(body) = payload {
        req = req.set_json(body);
    };
    if let Some(h) = headers {
        for (k, v) in h {
            let ln = String::from(k).to_lowercase();
            let hn = HeaderName::from_lowercase(ln.as_bytes())
                .expect("Could not get hn in create_request");
            let hv = HeaderValue::from_str(v.as_str()).expect("Could not get hv in create_request");
            req = req.insert_header((hn, hv));
        }
    }
    req
}

fn create_hawk_header(method: &str, port: u16, path: &str) -> String {
    // TestServer hardcodes its hostname to localhost and binds to a random
    // port
    let host = TEST_HOST;
    let payload = HawkPayload {
        expires: (Utc::now().timestamp() + 5) as f64,
        node: format!("http://{}:{}", host, port),
        salt: "wibble".to_string(),
        user_id: 42,
        fxa_uid: format!("xxx_test_uid_{}", *RAND_UID),
        fxa_kid: format!("xxx_test_kid_{}", *RAND_UID),
        hashed_fxa_uid: format!("xxx_test_hashed_fxa_uid_{}", *RAND_UID),
        hashed_device_id: "xxx_test".to_owned(),
        tokenserver_origin: Default::default(),
    };
    sign_hawk_payload(method, port, path, payload)
}

fn sign_hawk_payload(method: &str, port: u16, path: &str, payload: HawkPayload) -> String {
    let host = TEST_HOST;
    let payload =
        serde_json::to_string(&payload).expect("Could not get payload in create_hawk_header");
    let mut signature = Hmac::<Sha256>::new_from_slice(&SECRETS.signing_secret)
        .expect("Could not get signature in create_hawk_header");
    signature.update(payload.as_bytes());
    let signature = signature.finalize().into_bytes();
    let mut id: Vec<u8> = vec![];
    id.extend(payload.as_bytes());
    id.extend_from_slice(&signature);
    let id = engine::general_purpose::URL_SAFE.encode(&id);
    let token_secret = syncserver_common::hkdf_expand_32(
        format!("services.mozilla.com/tokenlib/v1/derive/{}", id).as_bytes(),
        Some(b"wibble"),
        &SECRETS.master_secret,
    )
    .expect("hkdf_expand_32 failed in create_hawk_header");
    let token_secret = engine::general_purpose::URL_SAFE.encode(token_secret);
    let request = RequestBuilder::new(method, host, port, path).request();
    let credentials = Credentials {
        id,
        key: Key::new(token_secret.as_bytes(), hawk::DigestAlgorithm::Sha256)
            .expect("Could not get key in create_hawk_header"),
    };
    let header = request
        .make_header(&credentials)
        .expect("Could not get header in create_hawk_header");
    format!("Hawk {}", header)
}

async fn test_endpoint(
    method: http::Method,
    path: &str,
    status: Option<StatusCode>,
    expected_body: Option<&str>,
) {
    for prefix in [None, Some("/firefox-sync")] {
        let settings = match prefix {
            None => None,
            Some(prefix) => {
                let mut settings = get_test_settings();
                settings.public_url = Some(format!("https://example.com{}", prefix).to_owned());
                Some(settings)
            }
        };

        let app = match settings.clone() {
            None => init_app!().await,
            Some(settings) => init_app!(settings).await,
        };

        let req = create_request(&method, path, None, None, settings.as_ref()).to_request();
        let sresp = app
            .call(req)
            .await
            .expect("Could not get sresp in test_endpoint");
        match status {
            None => assert!(sresp.response().status().is_success()),
            Some(status) => assert!(sresp.response().status() == status),
        };
        if let Some(x_body) = expected_body {
            let body = test::read_body(sresp).await;
            assert_eq!(body, x_body.as_bytes());
        }
    }
}

async fn test_endpoint_with_response<T>(method: http::Method, path: &str, assertions: &dyn Fn(T))
where
    T: DeserializeOwned,
{
    let settings = get_test_settings();
    let state = get_test_state(&settings).await;
    let metrics = state.metrics.clone();
    let app = test::init_service(build_app!(
        ReverseProxyState::from_settings(&settings),
        state,
        None::<tokenserver::ServerState>,
        Arc::clone(&SECRETS),
        build_cors(&settings),
        metrics
    ))
    .await;

    let req = create_request(&method, path, None, None, Some(&settings)).to_request();
    let sresponse = match app.call(req).await {
        Ok(v) => v,
        Err(e) => {
            panic!("test_endpoint_with_response: Block failed: {:?}", e);
        }
    };

    if !sresponse.response().status().is_success() {
        trace!(
            "⚠️ Warning: Returned error with status: {} and response: {:?}",
            sresponse.response().status(),
            sresponse.response()
        );
    }
    let body = test::read_body(sresponse).await;
    let result: T = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            panic!("test_endpoint_with_response: serde_json failed: {:?}", e);
        }
    };
    assertions(result)
}

async fn test_endpoint_with_body(
    method: http::Method,
    path: &str,
    body: serde_json::Value,
) -> Bytes {
    let settings = get_test_settings();
    let state = get_test_state(&settings).await;
    let metrics = state.metrics.clone();
    let app = test::init_service(build_app!(
        ReverseProxyState::from_settings(&settings),
        state,
        None::<tokenserver::ServerState>,
        Arc::clone(&SECRETS),
        build_cors(&settings),
        metrics
    ))
    .await;
    let req = create_request(&method, path, None, Some(body), Some(&settings)).to_request();
    let sresponse = app
        .call(req)
        .await
        .expect("Could not get sresponse in test_endpoint_with_body");
    println!("{sresponse:#?}");
    assert!(sresponse.response().status().is_success());
    test::read_body(sresponse).await
}

#[actix_rt::test]
async fn collections() {
    test_endpoint(
        http::Method::GET,
        "/1.5/42/info/collections",
        None,
        Some("{}"),
    )
    .await;
}

#[actix_rt::test]
async fn collection_counts() {
    test_endpoint(
        http::Method::GET,
        "/1.5/42/info/collection_counts",
        None,
        Some("{}"),
    )
    .await;
}

#[actix_rt::test]
async fn collection_usage() {
    test_endpoint(
        http::Method::GET,
        "/1.5/42/info/collection_usage",
        None,
        Some("{}"),
    )
    .await;
}

#[actix_rt::test]
async fn configuration() {
    test_endpoint(
        http::Method::GET,
        "/1.5/42/info/configuration",
        None,
        Some(
            &serde_json::to_string(&ServerLimits::default())
                .expect("Could not serde_json::to_string in test_endpoint"),
        ),
    )
    .await;
}

#[actix_rt::test]
async fn quota() {
    test_endpoint(
        http::Method::GET,
        "/1.5/42/info/quota",
        None,
        Some("[0.0,null]"),
    )
    .await;
}

#[actix_rt::test]
async fn delete_all() {
    test_endpoint(http::Method::DELETE, "/1.5/42", None, Some("null")).await;
    test_endpoint(http::Method::DELETE, "/1.5/42/storage", None, Some("null")).await;
}

#[actix_rt::test]
async fn delete_collection() {
    let start = SyncTimestamp::default();
    test_endpoint_with_response(
        http::Method::DELETE,
        "/1.5/42/storage/bookmarks",
        &move |result: DeleteBso| {
            assert!(
                result == SyncTimestamp::zero(),
                "Bad Bookmarks {:?} != 0",
                result
            );
        },
    )
    .await;
    test_endpoint_with_response(
        http::Method::DELETE,
        "/1.5/42/storage/bookmarks?ids=1,",
        &move |result: DeleteBso| {
            assert!(
                result > start,
                "Bad Bookmarks ids {:?} < {:?}",
                result,
                start
            );
        },
    )
    .await;
    test_endpoint_with_response(
        http::Method::DELETE,
        "/1.5/42/storage/bookmarks?ids=1,2,3",
        &move |result: DeleteBso| {
            assert!(
                result > start,
                "Bad Bookmarks ids, m {:?} < {:?}",
                result,
                start
            );
        },
    )
    .await;
}

mod collection_deletion_confirmation {
    use std::fmt::Debug;

    use actix_web::{body::MessageBody, dev::ServiceResponse, http::header::HeaderMap};

    use super::*;

    struct Reply {
        body: Value,
        headers: HeaderMap,
    }

    impl Reply {
        fn modified(&self) -> SyncTimestamp {
            SyncTimestamp::from_header(self.headers.get(X_LAST_MODIFIED).unwrap().to_str().unwrap())
                .unwrap()
        }
    }

    async fn send<S, B>(app: &S, request: test::TestRequest, expected: StatusCode) -> Reply
    where
        S: Service<actix_http::Request, Response = ServiceResponse<B>>,
        S::Error: Debug,
        B: MessageBody,
        B::Error: Debug,
    {
        let response = app.call(request.to_request()).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = test::read_body(response).await;
        assert_eq!(status, expected, "{}", String::from_utf8_lossy(&bytes));
        Reply {
            body: if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap()
            },
            headers,
        }
    }

    fn settings(require_confirmation: bool) -> Settings {
        let mut settings = get_test_settings();
        settings.syncstorage.database_use_test_transactions = false;
        settings.syncstorage.require_collection_delete_confirmation = require_confirmation;
        settings
    }

    fn collection() -> String {
        format!("delete_test_{:016x}", rand::random::<u64>())
    }

    fn user_request(
        user_id: u64,
        method: http::Method,
        path: &str,
        body: Option<Value>,
    ) -> test::TestRequest {
        let settings = get_test_settings();
        let identity = format!("delete_test_{user_id}");
        let payload = HawkPayload {
            expires: (Utc::now().timestamp() + 5) as f64,
            node: format!("http://{TEST_HOST}:{}", settings.port),
            salt: "wibble".to_owned(),
            user_id,
            fxa_uid: identity.clone(),
            fxa_kid: identity.clone(),
            hashed_fxa_uid: identity,
            hashed_device_id: "delete_test".to_owned(),
            tokenserver_origin: Default::default(),
        };
        let authorization = sign_hawk_payload(method.as_str(), settings.port, path, payload);
        create_request(method, path, None, body).insert_header(("Authorization", authorization))
    }

    #[actix_rt::test]
    async fn ignored_collection_deletion_preserves_data() {
        let user = rand::random_range(100_000_000..1_000_000_000_u64);
        let root = format!("/1.5/{user}");
        let info_path = format!("{root}/info/collections");
        let app = init_app!(settings(true)).await;
        let name = collection();
        let path = format!("{root}/storage/{name}");
        let full_path = format!("{path}?full=1&sort=index");
        let other_path = format!("{root}/storage/{}", collection());
        send(
            &app,
            user_request(
                user,
                http::Method::POST,
                &path,
                Some(json!([
                    {"id": "first", "payload": "keep first", "sortindex": 2},
                    {"id": "second", "payload": "keep second", "sortindex": 1},
                ])),
            ),
            StatusCode::OK,
        )
        .await;
        // 10 ms between writes so their timestamps differ
        actix_rt::time::sleep(Duration::from_millis(10)).await;
        let batch = send(
            &app,
            user_request(
                user,
                http::Method::POST,
                &format!("{path}?batch=true"),
                Some(json!([{"id": "queued", "payload": "keep pending batch"}])),
            ),
            StatusCode::ACCEPTED,
        )
        .await;
        assert_eq!(batch.body["success"], json!(["queued"]));
        assert_eq!(batch.body["failed"], json!({}));

        // Modify another collection so storage and target collection timestamps differ.
        actix_rt::time::sleep(Duration::from_millis(10)).await;
        send(
            &app,
            user_request(
                user,
                http::Method::PUT,
                &format!("{other_path}/other"),
                Some(json!({"payload": "other collection"})),
            ),
            StatusCode::OK,
        )
        .await;
        let records = send(
            &app,
            user_request(user, http::Method::GET, &full_path, None),
            StatusCode::OK,
        )
        .await;
        let collections = send(
            &app,
            user_request(user, http::Method::GET, &info_path, None),
            StatusCode::OK,
        )
        .await;
        assert_eq!(records.body.as_array().unwrap().len(), 2);
        assert_eq!(records.body[0]["payload"], "keep first");
        assert_eq!(records.body[1]["payload"], "keep second");
        assert!(collections.body.get(&name).is_some());
        assert!(collections.modified() > records.modified());

        let assert_preserved = async || {
            for (route, before) in [
                (full_path.as_str(), &records),
                (info_path.as_str(), &collections),
            ] {
                let after = send(
                    &app,
                    user_request(user, http::Method::GET, route, None),
                    StatusCode::OK,
                )
                .await;
                assert_eq!(after.body, before.body);
                assert_eq!(after.modified(), before.modified());
            }
        };

        for confirmation in [
            vec![],
            vec![""],
            vec!["0"],
            vec!["true"],
            vec!["0", "1"],
            vec!["1,1"],
            vec!["1, 1"],
        ] {
            let mut request = user_request(user, http::Method::DELETE, &path, None);
            for value in confirmation {
                request = request.append_header(("X-Confirm-Delete", value));
            }
            let ignored = send(&app, request, StatusCode::OK).await;
            assert_eq!(ignored.body, json!(collections.modified()));
            assert_eq!(ignored.modified(), records.modified());
            assert!(ignored.headers.contains_key("X-Weave-Timestamp"));
            assert_preserved().await;
        }

        let modified = records.modified().as_header();
        for (header, value, expected) in [
            (
                "X-If-Modified-Since",
                modified.as_str(),
                StatusCode::NOT_MODIFIED,
            ),
            (
                "X-If-Unmodified-Since",
                "0",
                StatusCode::PRECONDITION_FAILED,
            ),
            ("X-If-Modified-Since", "0", StatusCode::OK),
            ("X-If-Unmodified-Since", modified.as_str(), StatusCode::OK),
        ] {
            let response = send(
                &app,
                user_request(user, http::Method::DELETE, &path, None)
                    .insert_header((header, value)),
                expected,
            )
            .await;
            assert_eq!(response.modified(), records.modified());
            if expected == StatusCode::OK {
                assert_eq!(response.body, json!(collections.modified()));
            } else {
                assert!(response.body.is_null());
            }
            assert_preserved().await;
        }
    }

    #[actix_rt::test]
    async fn collection_deletion_metrics() {
        crate::logging::init_logging(false).unwrap();
        for require_confirmation in [false, true] {
            let mut settings = get_test_settings();
            settings.syncstorage.require_collection_delete_confirmation = require_confirmation;
            let mut state = get_test_state(&settings).await;
            let (recorded, sink) = SpyMetricSink::new();
            state.metrics = Arc::new(StatsdClient::builder("syncstorage", sink).build());
            let app = init_app!(settings, state).await;

            for (name, query, confirmation, whole, ignored_when_enabled) in [
                ("bookmarks", "", None, 1, true),
                ("bookmarks", "", Some("1"), 1, false),
                ("bookmarks", "", Some("invalid"), 1, true),
                ("bookmarks", "?ids=record", None, 0, false),
                ("tabs", "", None, 1, false),
            ] {
                let user = rand::random_range(100_000_000..1_000_000_000_u64);
                let path = format!("/1.5/{user}/storage/{name}{query}");
                let mut request = user_request(user, http::Method::DELETE, &path, None);
                if let Some(value) = confirmation {
                    request = request.insert_header(("X-Confirm-Delete", value));
                }
                send(&app, request, StatusCode::OK).await;
                let lines: Vec<_> = recorded
                    .try_iter()
                    .map(|line| String::from_utf8(line).unwrap())
                    .collect();
                let count = |name| {
                    lines
                        .iter()
                        .filter(|line| line.starts_with(&format!("syncstorage.{name}:1|c")))
                        .count()
                };
                assert_eq!(count("request.delete_collection"), whole, "{lines:?}");
                assert_eq!(
                    count("request.delete_collection_ignored"),
                    usize::from(require_confirmation && ignored_when_enabled),
                    "{lines:?}"
                );
                assert_eq!(count("request.delete_bsos"), 1 - whole, "{lines:?}");
            }
        }
    }

    #[actix_rt::test]
    async fn legacy_and_confirmed_collection_deletion() {
        let user = rand::random_range(100_000_000..1_000_000_000_u64);
        let root = format!("/1.5/{user}");
        let info_path = format!("{root}/info/collections");
        for require_confirmation in [false, true] {
            let app = init_app!(settings(require_confirmation)).await;
            for (confirmation, confirmed) in [
                (vec![], false),
                (vec!["invalid"], false),
                (vec!["1"], true),
                (vec!["1", "1"], true),
                (vec!["1", "0"], true),
            ] {
                if require_confirmation && !confirmed {
                    continue;
                }
                let name = collection();
                let path = format!("{root}/storage/{name}");
                send(
                    &app,
                    user_request(
                        user,
                        http::Method::PUT,
                        &format!("{path}/record"),
                        Some(json!({"payload": "delete me"})),
                    ),
                    StatusCode::OK,
                )
                .await;
                let before = send(
                    &app,
                    user_request(user, http::Method::GET, &format!("{path}/record"), None),
                    StatusCode::OK,
                )
                .await;
                assert_eq!(before.body["payload"], "delete me");
                let mut request = user_request(user, http::Method::DELETE, &path, None);
                for value in confirmation {
                    request = request.append_header(("x-CoNfIrM-dElEtE", value));
                }
                actix_rt::time::sleep(Duration::from_millis(10)).await;
                let deleted = send(&app, request, StatusCode::OK).await;
                assert!(deleted.body.is_number());
                send(
                    &app,
                    user_request(user, http::Method::GET, &format!("{path}/record"), None),
                    StatusCode::NOT_FOUND,
                )
                .await;
                let collections = send(
                    &app,
                    user_request(user, http::Method::GET, &info_path, None),
                    StatusCode::OK,
                )
                .await;
                assert!(collections.body.get(&name).is_none());
            }
        }
    }

    #[actix_rt::test]
    async fn tabs_deletion_needs_no_confirmation() {
        let user = rand::random_range(100_000_000..1_000_000_000_u64);
        let path = format!("/1.5/{user}/storage/tabs");
        let app = init_app!(settings(true)).await;
        send(
            &app,
            user_request(
                user,
                http::Method::PUT,
                &format!("{path}/record"),
                Some(json!({"payload": "delete me"})),
            ),
            StatusCode::OK,
        )
        .await;
        actix_rt::time::sleep(Duration::from_millis(10)).await;
        send(
            &app,
            user_request(user, http::Method::DELETE, &path, None),
            StatusCode::OK,
        )
        .await;
        send(
            &app,
            user_request(user, http::Method::GET, &format!("{path}/record"), None),
            StatusCode::NOT_FOUND,
        )
        .await;
    }

    #[actix_rt::test]
    async fn selected_and_single_record_deletion() {
        let user = rand::random_range(100_000_000..1_000_000_000_u64);
        let root = format!("/1.5/{user}");
        let app = init_app!(settings(true)).await;
        let path = format!("{root}/storage/{}", collection());
        send(
            &app,
            user_request(
                user,
                http::Method::POST,
                &path,
                Some(json!([
                    {"id": "selected", "payload": "selected"},
                    {"id": "single", "payload": "single"},
                    {"id": "keep", "payload": "keep"},
                ])),
            ),
            StatusCode::OK,
        )
        .await;
        let single = send(
            &app,
            user_request(user, http::Method::GET, &format!("{path}/single"), None),
            StatusCode::OK,
        )
        .await;
        actix_rt::time::sleep(Duration::from_millis(10)).await;
        let selected = send(
            &app,
            user_request(
                user,
                http::Method::DELETE,
                &format!("{path}?ids=,selected,,"),
                None,
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(selected.body, json!(selected.modified()));
        send(
            &app,
            user_request(user, http::Method::GET, &format!("{path}/selected"), None),
            StatusCode::NOT_FOUND,
        )
        .await;
        actix_rt::time::sleep(Duration::from_millis(10)).await;
        let deleted = send(
            &app,
            user_request(user, http::Method::DELETE, &format!("{path}/single"), None),
            StatusCode::OK,
        )
        .await;
        assert!(deleted.body["modified"].is_number());
        assert_eq!(deleted.modified(), single.modified());
        send(
            &app,
            user_request(user, http::Method::GET, &format!("{path}/single"), None),
            StatusCode::NOT_FOUND,
        )
        .await;
        let remaining = send(
            &app,
            user_request(user, http::Method::GET, &format!("{path}?full=1"), None),
            StatusCode::OK,
        )
        .await;
        assert_eq!(remaining.body.as_array().unwrap().len(), 1);
        assert_eq!(remaining.body[0]["payload"], "keep");
        actix_rt::time::sleep(Duration::from_millis(10)).await;
        send(
            &app,
            user_request(user, http::Method::DELETE, &path, None)
                .insert_header(("X-Confirm-Delete", "1")),
            StatusCode::OK,
        )
        .await;
    }
}

#[actix_rt::test]
async fn get_collection() {
    test_endpoint_with_response(
        http::Method::GET,
        "/1.5/42/storage/bookmarks",
        &move |collection: Vec<GetBso>| {
            assert_eq!(collection.len(), 0);
        },
    )
    .await;
    test_endpoint_with_response(
        http::Method::GET,
        "/1.5/42/storage/nonexistent",
        &move |collection: Vec<GetBso>| {
            assert_eq!(collection.len(), 0);
        },
    )
    .await;
}

#[actix_rt::test]
async fn post_collection() {
    let start = SyncTimestamp::default();
    let res_body = json!([params::PostCollectionBso {
        id: "foo".to_string(),
        sortindex: Some(0),
        payload: Some("bar".to_string()),
        payload_link: None,
        payload_size: None,
        ttl: Some(31_536_000),
    }]);
    let bytes =
        test_endpoint_with_body(http::Method::POST, "/1.5/42/storage/bookmarks", res_body).await;
    let result: Value =
        serde_json::from_slice(&bytes).expect("Could not get result in post_collection");
    let modified: SyncTimestamp =
        serde_json::from_value(result["modified"].clone()).expect("modified as SyncTimestamp");
    assert!(modified >= start);
    assert_eq!(result["success"].as_array().unwrap().len(), 1);
    assert_eq!(result["failed"].as_object().unwrap().len(), 0);
}

#[actix_rt::test]
async fn delete_bso() {
    test_endpoint(
        http::Method::DELETE,
        "/1.5/42/storage/bookmarks/wibble",
        Some(StatusCode::NOT_FOUND),
        None,
    )
    .await;
}

#[actix_rt::test]
async fn get_bso() {
    test_endpoint(
        http::Method::GET,
        "/1.5/42/storage/bookmarks/wibble",
        Some(StatusCode::NOT_FOUND),
        None,
    )
    .await;
}

#[actix_rt::test]
async fn put_bso() {
    let start = SyncTimestamp::default();
    let bytes = test_endpoint_with_body(
        http::Method::PUT,
        "/1.5/42/storage/bookmarks/wibble",
        json!(BsoBody::default()),
    )
    .await;
    let result: PutBso = serde_json::from_slice(&bytes).expect("Could not get result in put_bso");
    assert!(result >= start);
}

#[actix_rt::test]
async fn bsos_can_have_a_collection_field() {
    let start = SyncTimestamp::default();
    // test that "collection" is accepted, even if ignored
    let bso1 = json!({"id": "global", "collection": "meta", "payload": "SomePayload"});
    let bsos = json!(
        [bso1,
         {"id": "2", "collection": "foo", "payload": "SomePayload"},
    ]);
    let bytes = test_endpoint_with_body(http::Method::POST, "/1.5/42/storage/meta", bsos).await;
    let result: Value = serde_json::from_slice(&bytes)
        .expect("Could not get result in bsos_can_have_a_collection_field");
    assert_eq!(result["success"].as_array().unwrap().len(), 2);
    assert_eq!(result["failed"].as_object().unwrap().len(), 0);

    let bytes =
        test_endpoint_with_body(http::Method::PUT, "/1.5/42/storage/meta/global", bso1).await;
    let result2: PutBso = serde_json::from_slice(&bytes)
        .expect("Could not get result2 in bsos_can_have_a_collection_field");
    assert!(result2 >= start);
}

#[actix_rt::test]
async fn invalid_content_type() {
    let path = "/1.5/42/storage/bookmarks/wibble";
    let app = init_app!().await;

    let mut headers = HashMap::new();
    headers.insert("Content-Type", "application/javascript".to_owned());
    let req = create_request(
        &http::Method::PUT,
        path,
        Some(headers.clone()),
        Some(json!(BsoBody {
            id: Some("wibble".to_string()),
            sortindex: Some(0),
            payload: Some("wibble".to_string()),
            ttl: Some(31_536_000),
            ..Default::default()
        })),
        None,
    )
    .to_request();

    let response = app
        .call(req)
        .await
        .expect("Could not get response in invalid_content_type");

    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let path = "/1.5/42/storage/bookmarks";

    let req = create_request(
        &http::Method::POST,
        path,
        Some(headers.clone()),
        Some(json!([BsoBody {
            id: Some("wibble".to_string()),
            sortindex: Some(0),
            payload: Some("wibble".to_string()),
            ttl: Some(31_536_000),
            ..Default::default()
        }])),
        None,
    )
    .to_request();

    let response2 = app
        .call(req)
        .await
        .expect("Could not get response2 in invalid_content_type");
    assert_eq!(response2.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[actix_rt::test]
async fn invalid_batch_post() {
    let app = init_app!().await;

    let mut headers = HashMap::new();
    headers.insert("accept", "application/json".to_owned());
    let req = create_request(
        &http::Method::POST,
        "/1.5/42/storage/tabs?batch=sammich",
        Some(headers),
        Some(json!([
            {"id": "123", "payload": "xxx", "sortindex": 23},
            {"id": "456", "payload": "xxxasdf", "sortindex": 23}
        ])),
        None,
    )
    .to_request();

    let response = app
        .call(req)
        .await
        .expect("Could not get response in invalid_batch_post");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = String::from_utf8(test::read_body(response).await.to_vec())
        .expect("Could not get body in invalid_batch_post");
    assert_eq!(body, "0");
}

#[actix_rt::test]
async fn accept_new_or_dev_ios() {
    let app = init_app!().await;
    let mut headers = HashMap::new();
    headers.insert(
        "User-Agent",
        "Firefox-iOS-Sync/23.0b17297 (iPhone; iPhone OS 12.4) (Firefox)".to_owned(),
    );

    let req = create_request(
        &http::Method::GET,
        "/1.5/42/info/collections",
        Some(headers),
        None,
        None,
    )
    .to_request();
    let response = app.call(req).await.unwrap();
    assert!(response.status().is_success());

    let mut headers = HashMap::new();
    headers.insert(
        "User-Agent",
        "Firefox-iOS-Sync/0.0.1b1 (iPhone; iPhone OS 13.5) (Fennec (eoger))".to_owned(),
    );

    let req = create_request(
        &http::Method::GET,
        "/1.5/42/info/collections",
        Some(headers),
        None,
        None,
    )
    .to_request();
    let response = app.call(req).await.unwrap();
    assert!(response.status().is_success());

    let mut headers = HashMap::new();
    headers.insert(
        "User-Agent",
        "Firefox-iOS-Sync/dev (iPhone; iPhone OS 13.5) (Fennec (eoger))".to_owned(),
    );

    let req = create_request(
        &http::Method::GET,
        "/1.5/42/info/collections",
        Some(headers),
        None,
        None,
    )
    .to_request();
    let response = app.call(req).await.unwrap();
    assert!(response.status().is_success());
}

#[actix_rt::test]
async fn reject_old_ios() {
    let app = init_app!().await;
    let mut headers = HashMap::new();
    headers.insert(
        "User-Agent",
        "Firefox-iOS-Sync/18.0b1 (iPhone; iPhone OS 13.2.2) (Fennec (synctesting))".to_owned(),
    );

    let req = create_request(
        &http::Method::GET,
        "/1.5/42/info/collections",
        Some(headers.clone()),
        None,
        None,
    )
    .to_request();
    let response = app.call(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let req = create_request(
        &http::Method::POST,
        "/1.5/42/storage/tabs?batch=sammich",
        Some(headers),
        Some(json!([
            {"id": "123", "payload": "xxx", "sortindex": 23},
        ])),
        None,
    )
    .to_request();
    let response = app.call(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = String::from_utf8(test::read_body(response).await.to_vec()).unwrap();
    assert_eq!(body, "0");
}

#[actix_rt::test]
async fn info_configuration_xlm() {
    let app = init_app!().await;
    let req = create_request(
        &http::Method::GET,
        "/1.5/42/info/configuration",
        None,
        None,
        None,
    )
    .to_request();
    let response = app.call(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let xlm = response.headers().get(X_LAST_MODIFIED);
    assert!(xlm.is_some());
    assert_eq!(
        xlm.unwrap()
            .to_str()
            .expect("Couldn't parse X-Last-Modified"),
        "0.00"
    );
}

#[actix_rt::test]
async fn overquota() {
    let mut settings = get_test_settings();
    settings.syncstorage.enable_quota = true;
    settings.syncstorage.enforce_quota = true;
    settings.syncstorage.limits.max_quota_limit = 5;
    // persist the db across requests
    settings.syncstorage.database_use_test_transactions = false;
    let app = init_app!(settings).await;

    // Clear out any data that's already in the store.
    let req = create_request(
        &http::Method::DELETE,
        "/1.5/42/storage",
        None,
        None,
        Some(&settings),
    )
    .to_request();
    let resp = app.call(req).await.unwrap();
    assert!(resp.response().status().is_success());

    // Quota is enforced before the write, allowing one write to go over
    let req = create_request(
        &http::Method::PUT,
        "/1.5/42/storage/xxx_col2/12345",
        None,
        Some(json!(
            {"payload": "*".repeat(500)}
        )),
        Some(&settings),
    )
    .to_request();
    let response = app.call(req).await.unwrap();
    let status = response.status();
    assert_eq!(status, StatusCode::OK);

    // avoid the request calls running so quickly that they trigger a 503
    actix_rt::time::sleep(Duration::from_millis(10)).await;

    let req = create_request(
        &http::Method::PUT,
        "/1.5/42/storage/xxx_col2/12345",
        None,
        Some(json!(
            {"payload": "*".repeat(500)}
        )),
        Some(&settings),
    )
    .to_request();
    let response = app.call(req).await.unwrap();
    let status = response.status();
    assert_eq!(status, StatusCode::FORBIDDEN);
    let body = String::from_utf8(test::read_body(response).await.to_vec()).unwrap();
    // WeaveError::OverQuota
    assert_eq!(body, "14");

    // Delete any persisted data

    // XXX: this should run as cleanup regardless of test failure but it's
    // difficult. e.g. FutureExt::catch_unwind isn't compatible w/ actix-web
    let req = create_request(
        &http::Method::DELETE,
        "/1.5/42/storage",
        None,
        None,
        Some(&settings),
    )
    .to_request();
    let resp = app.call(req).await.unwrap();
    assert!(resp.response().status().is_success());
}

#[actix_rt::test]
async fn heartbeat_checks_tokenserver_db_when_enabled() {
    use tokenserver_db::mock::MockDbPool;

    // (Tokenserver pool, expected HTTP status, expected `tokenserver_database`).
    // `None` means that the key must be absent, which is different from a null value.
    for (pool, status, tokenserver_database) in [
        (None, StatusCode::OK, None),
        (Some(MockDbPool::new()), StatusCode::OK, Some(json!("Ok"))),
        (
            Some(MockDbPool::unavailable()),
            StatusCode::SERVICE_UNAVAILABLE,
            Some(json!("Unknown")),
        ),
        (
            Some(MockDbPool::with_failing_check()),
            StatusCode::SERVICE_UNAVAILABLE,
            Some(json!("Unknown")),
        ),
    ] {
        let settings = get_test_settings();
        let state = get_test_state(&settings).await;
        let metrics = state.metrics.clone();
        let tokenserver_state = pool.map(|pool| {
            tokenserver::handlers::tests::make_state_with_db_pool(vec![], Box::new(pool))
        });
        let app = test::init_service(build_app!(
            state,
            tokenserver_state.clone(),
            Arc::clone(&SECRETS),
            build_cors(&settings),
            metrics
        ))
        .await;

        let req = create_request(http::Method::GET, "/__heartbeat__", None, None).to_request();
        let resp = app.call(req).await.unwrap();
        assert_eq!(resp.status(), status);
        let body: Value = test::read_body_json(resp).await;
        assert_eq!(body["database"], "Ok");
        assert_eq!(
            body.get("tokenserver_database"),
            tokenserver_database.as_ref()
        );
        let expected = if status == StatusCode::OK {
            "Ok"
        } else {
            "Err"
        };
        assert_eq!(body["status"], expected);
    }
}

#[actix_rt::test]
async fn lbheartbeat_max_pool_size_check() {
    let mut settings = get_test_settings();
    settings.syncstorage.database_pool_max_size = 10;

    let app = init_app!(settings).await;

    // Test all is well.
    let lb_req = create_request(
        &http::Method::GET,
        "/__lbheartbeat__",
        None,
        None,
        Some(&settings),
    )
    .to_request();
    let sresp = app.call(lb_req).await.unwrap();
    let status = sresp.status();
    // Uncomment only for debugging purposes:
    // dbg!(status, test::read_body(sresp).await);
    assert!(status.is_success());

    // Exhaust the connections.
    let mut headers: HashMap<&str, String> = HashMap::new();
    headers.insert("TEST_CONNECTIONS", "10".to_owned());
    headers.insert("TEST_IDLES", "0".to_owned());
    let req = create_request(
        &http::Method::GET,
        "/__lbheartbeat__",
        Some(headers.clone()),
        None,
        Some(&settings),
    )
    .to_request();
    let sresp = app.call(req).await.unwrap();
    let status = sresp.status();
    // Uncomment only for debugging purposes:
    // dbg!(status, test::read_body(sresp).await);
    assert!(status == StatusCode::INTERNAL_SERVER_ERROR);

    // check duration for exhausted connections
    actix_rt::time::sleep(Duration::from_secs(1)).await;
    let req = create_request(
        &http::Method::GET,
        "/__lbheartbeat__",
        Some(headers),
        None,
        Some(&settings),
    )
    .to_request();
    let sresp = app.call(req).await.unwrap();
    let status = sresp.status();
    let body = test::read_body(sresp).await;
    let resp: HashMap<String, serde_json::value::Value> =
        serde_json::de::from_str(std::str::from_utf8(body.as_ref()).unwrap()).unwrap();
    // Uncomment only for debugging purposes:
    // dbg!(status, body, &resp);
    assert!(status == StatusCode::INTERNAL_SERVER_ERROR);
    assert!(resp.get("duration_ms").unwrap().as_u64().unwrap() > 1000);

    // check recovery
    let mut headers: HashMap<&str, String> = HashMap::new();
    headers.insert("TEST_CONNECTIONS", "5".to_owned());
    headers.insert("TEST_IDLES", "5".to_owned());
    let req = create_request(
        &http::Method::GET,
        "/__lbheartbeat__",
        Some(headers),
        None,
        Some(&settings),
    )
    .to_request();
    let sresp = app.call(req).await.unwrap();
    let status = sresp.status();
    // Uncomment only for debugging purposes:
    // dbg!(status, test::read_body(sresp).await);
    assert!(status == StatusCode::OK);
}

#[actix_rt::test]
async fn lbheartbeat_ttl_check() {
    let mut settings = get_test_settings();
    settings.syncstorage.lbheartbeat_ttl = Some(2);
    settings.syncstorage.lbheartbeat_ttl_jitter = 60;

    let app = init_app!(settings).await;

    let lb_req = create_request(
        &http::Method::GET,
        "/__lbheartbeat__",
        None,
        None,
        Some(&settings),
    )
    .to_request();
    let sresp = app.call(lb_req).await.unwrap();
    assert!(sresp.status().is_success());

    actix_rt::time::sleep(Duration::from_secs(3)).await;

    let lb_req = create_request(
        &http::Method::GET,
        "/__lbheartbeat__",
        None,
        None,
        Some(&settings),
    )
    .to_request();
    let sresp = app.call(lb_req).await.unwrap();
    assert_eq!(sresp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[actix_rt::test]
async fn error_endpoint_logging_check() {
    temp_env::async_with_vars(
        [("SENTRY_DSN", None::<&str>), ("RUST_BACKTRACE", Some("1"))],
        async {
            let app = init_app!().await;

            let capture = crate::logging::capture::Capture::default();
            let _guard =
                tracing::subscriber::set_default(capture.subscriber(tracing::Level::ERROR));

            let req = test::TestRequest::get().uri("/__error__").to_request();
            let resp = test::call_service(&app, req).await;

            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

            let log_msg = capture.lines().join("\n");

            assert!(
                log_msg.contains("Oh Noes!"),
                "Unexpected error message: {log_msg}",
            );
            // Look for the fn name in the backtrace.
            assert!(
                log_msg.contains("test_error"),
                "Unexpected error message: {log_msg}",
            );
        },
    )
    .await;
}

#[actix_rt::test]
async fn put_bso_offloads_to_gcs() {
    let mut settings = get_test_settings();
    if !settings.syncstorage.uses_spanner() {
        // TODO: should be Spanner only (for now)
        return;
    }
    let collection = uuid::Uuid::new_v4().simple().to_string();
    let expected_id = {
        let setup_state = get_test_state(&settings).await;
        let mut db = setup_state.db_pool.get().await.unwrap();
        db.begin(true).await.unwrap();
        let id = db.create_collection(&collection).await.unwrap();
        db.commit().await.unwrap();
        id
    };

    // Mock GCS: match the JSON multipart upload to bsos's bucket. The matcher
    // inspects the multipart body for `committed=false` metadata and a
    // `customTime` field; if either is missing the expectation goes
    // unsatisfied and Server::Drop panics.
    let server = Server::run();
    server.expect(
        Expectation::matching(all_of![
            request::method_path("POST", "/upload/storage/v1/b/test-bucket/o"),
            request::query(url_decoded(contains(("uploadType", "multipart")))),
            request::body(matches(format!(r#""collection_id"\s*:\s*"{expected_id}""#))),
            request::body(matches(r#""committed""#)),
            request::body(matches(r#""false""#)),
            request::body(matches(r#""customTime""#)),
            request::query(url_decoded(contains((
                "name",
                matches(format!(r"^v1/[^/]+/{expected_id}/[0-9a-f]{{32}}$"))
            )))),
        ])
        .respond_with(
            status_code(200)
                .append_header("content-type", "application/json")
                .body(
                    serde_json::json!({
                        "name": "test-object",
                        "bucket": "test-bucket",
                    })
                    .to_string(),
                ),
        ),
    );

    settings.syncstorage.gcs_payload_bucket = Some("test-bucket".to_owned());
    settings.syncstorage.gcs_payload_offload_collections = vec![collection.to_owned()];
    settings.syncstorage.gcs_endpoint = Some(format!("http://{}", server.addr()));

    let app = init_app!(settings).await;

    let req = create_request(
        http::Method::PUT,
        &format!("/1.5/42/storage/{collection}/wibble"),
        None,
        Some(json!({ "payload": "hello world" })),
    )
    .to_request();
    let resp = app
        .call(req)
        .await
        .expect("Could not get resp in put_bso_offloads_to_gcs");
    assert!(
        resp.response().status().is_success(),
        "put_bso failed: {:?}",
        resp.response()
    );

    // mock shouldn't see tabs offloaded to GCS
    let req = create_request(
        http::Method::PUT,
        "/1.5/42/storage/tabs/wobble",
        None,
        Some(json!({ "payload": "hello world" })),
    )
    .to_request();
    let resp = app
        .call(req)
        .await
        .expect("Could not get resp in put_bso_offloads_to_gcs");
    assert!(
        resp.response().status().is_success(),
        "put_bso failed: {:?}",
        resp.response()
    );
}

#[cfg(feature = "spanner")]
#[actix_rt::test]
async fn put_and_post_create_missing_offload_collection() {
    let mut settings = get_test_settings();
    let collection = uuid::Uuid::new_v4().simple().to_string();
    let mut server = Server::run();
    // `id` is a regex for the collection id in the object name.
    let upload = |id: &str| {
        Expectation::matching(all_of![
            request::method_path("POST", "/upload/storage/v1/b/test-bucket/o"),
            request::query(url_decoded(contains((
                "name",
                matches(format!(r"^v1/[^/]+/{id}/[0-9a-f]{{32}}$"))
            )))),
        ])
        .respond_with(
            status_code(200)
                .append_header("content-type", "application/json")
                .body(json!({ "name": "test-object", "bucket": "test-bucket" }).to_string()),
        )
    };

    settings.syncstorage.gcs_payload_bucket = Some("test-bucket".to_owned());
    settings.syncstorage.gcs_payload_offload_collections = vec![collection.clone()];
    settings.syncstorage.gcs_endpoint = Some(format!("http://{}", server.addr()));

    let state = get_test_state(&settings).await;
    let pool = state.db_pool.clone();
    let app = init_app!(settings, state).await;

    // The collection has no row, so the PUT creates it.
    server.expect(upload(r"\d+"));
    let req = create_request(
        http::Method::PUT,
        &format!("/1.5/42/storage/{collection}/wibble"),
        None,
        Some(json!({ "payload": "hello world" })),
    )
    .to_request();
    let resp = app.call(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    server.verify_and_clear();

    // Read the id from the table: the PUT also put it in the cache.
    let id = {
        let mut db = pool.get().await.unwrap();
        db.clear_coll_cache().await.unwrap();
        db.get_collection_id(&collection).await.unwrap()
    };

    // The POST must put the same id in the object name.
    server.expect(upload(&id.to_string()));
    let req = create_request(
        http::Method::POST,
        &format!("/1.5/42/storage/{collection}"),
        None,
        Some(json!([{ "id": "wibble", "payload": "hello world" }])),
    )
    .to_request();
    let resp = app.call(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[actix_rt::test]
async fn post_collection_offloads_to_gcs() {
    let mut settings = get_test_settings();
    if !settings.syncstorage.uses_spanner() {
        // TODO: should be Spanner only (for now)
        return;
    }

    // Mock GCS: expect one multipart upload per BSO in the batch. `times(3)` asserts all three
    // BSOs were uploaded.
    const BSO_COUNT: usize = 3;
    let server = Server::run();
    server.expect(
        Expectation::matching(all_of![
            request::method_path("POST", "/upload/storage/v1/b/test-bucket/o"),
            request::query(url_decoded(contains(("uploadType", "multipart")))),
            request::body(matches(r#""collection_id"\s*:\s*"7""#)),
            request::body(matches(r#""committed""#)),
            request::body(matches(r#""false""#)),
            request::body(matches(r#""customTime""#)),
            request::query(url_decoded(contains((
                "name",
                matches(r"^v1/[^/]+/7/[0-9a-f]{32}$")
            )))),
        ])
        .times(BSO_COUNT)
        .respond_with(
            status_code(200)
                .append_header("content-type", "application/json")
                .body(
                    serde_json::json!({
                        "name": "test-object",
                        "bucket": "test-bucket",
                    })
                    .to_string(),
                ),
        ),
    );

    settings.syncstorage.gcs_payload_bucket = Some("test-bucket".to_owned());
    settings.syncstorage.gcs_payload_offload_collections = vec!["bookmarks".to_owned()];
    settings.syncstorage.gcs_endpoint = Some(format!("http://{}", server.addr()));

    let app = init_app!(settings).await;

    let body = json!(
        (0..BSO_COUNT)
            .map(|i| json!({ "id": format!("bso{i}"), "payload": format!("payload-{i}") }))
            .collect::<Vec<_>>()
    );
    let req = create_request(
        http::Method::POST,
        "/1.5/42/storage/bookmarks",
        None,
        Some(body),
    )
    .to_request();
    let resp = app
        .call(req)
        .await
        .expect("Could not get resp in post_collection_offloads_to_gcs");
    assert!(
        resp.response().status().is_success(),
        "post_collection failed: {:?}",
        resp.response()
    );
}

fn limits_with_override(name: &str, override_: CollectionLimitOverride) -> ServerLimits {
    let mut limits = ServerLimits::default();
    limits.collections.insert(name.to_owned(), override_);
    limits
}

#[::core::prelude::v1::test]
fn limits_json_advertises_collection_overrides() {
    let limits = limits_with_override(
        "newtab-images",
        CollectionLimitOverride {
            max_record_payload_bytes: Some(20_971_520),
            max_post_bytes: Some(26_214_400),
            max_request_bytes: Some(26_218_496),
        },
    );
    let json: Value = serde_json::from_str(&build_limits_json(&limits)).unwrap();
    assert_eq!(
        json["collections"]["newtab-images"]["max_record_payload_bytes"],
        json!(20_971_520)
    );
    assert_eq!(
        json["collections"]["newtab-images"]["max_post_bytes"],
        json!(26_214_400)
    );
    assert_eq!(
        json["collections"]["newtab-images"]["max_request_bytes"],
        json!(26_218_496)
    );
    // Global (default) fields are still advertised alongside the override map.
    assert!(json.get("max_record_payload_bytes").is_some());
    assert!(json.get("max_post_bytes").is_some());
    assert!(json.get("max_request_bytes").is_some());
}

#[::core::prelude::v1::test]
fn limits_json_omits_collections_when_none_overridden() {
    let json: Value = serde_json::from_str(&build_limits_json(&ServerLimits::default())).unwrap();
    assert!(json.get("collections").is_none());
    assert!(json.get("max_record_payload_bytes").is_some());
}

#[actix_rt::test]
async fn request_duration_is_emitted_for_requests_rejected_before_routing() {
    crate::logging::init_logging(false).unwrap();
    let settings = get_test_settings();
    let mut state = get_test_state(&settings).await;
    let (recorded, sink) = SpyMetricSink::new();
    state.metrics = Arc::new(StatsdClient::builder("syncstorage", sink).build());
    let app = init_app!(settings, state).await;

    // The reject-UA middleware answers this before any handler runs. A timing
    // is still emitted, which is only true if `request_metrics` wraps the
    // whole chain in `build_app!` rather than just the handlers.
    let mut headers = HashMap::new();
    headers.insert(
        "User-Agent",
        "Firefox-iOS-Sync/18.0b1 (iPhone; iPhone OS 13.2.2) (Fennec (synctesting))".to_owned(),
    );
    let req = create_request(
        http::Method::GET,
        "/1.5/42/info/collections",
        Some(headers),
        None,
    )
    .to_request();
    let response = app.call(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let lines: Vec<String> = recorded
        .try_iter()
        .map(|line| String::from_utf8(line).expect("statsd line was not utf-8"))
        .collect();
    let timing = lines
        .iter()
        .find(|line| line.starts_with("syncstorage.request.duration:"))
        .unwrap_or_else(|| panic!("no request.duration emitted; got {lines:?}"));
    for tag in [
        "route:/1.5/{uid}/info/collections",
        "method:GET",
        "status:503",
    ] {
        assert!(timing.contains(tag), "missing tag {tag}: {timing}");
    }
}

/// Sign a request the way `delete_user_syncstorage_data` does in production:
/// mint via `Tokenlib`, then sign with hawk's client.
///
/// Deliberately does not reuse `create_hawk_header`, which hand-rolls the token
/// so it can control the payload. The point here is to exercise the real mint
/// path end to end against a real node.
fn create_minted_hawk_header(method: &str, port: u16, path: &str, uid: i64) -> String {
    let shared_secret =
        String::from_utf8(SECRETS.master_secret.clone()).expect("Could not read the master secret");
    let plaintext = tokenserver_auth::MakeTokenPlaintext {
        node: format!("http://{}:{}", TEST_HOST, port),
        fxa_kid: format!("xxx_test_kid_{}", *RAND_UID),
        fxa_uid: format!("xxx_test_uid_{}", *RAND_UID),
        hashed_device_id: "xxx_test".to_owned(),
        hashed_fxa_uid: format!("xxx_test_hashed_fxa_uid_{}", *RAND_UID),
        expires: (Utc::now().timestamp() + 300) as u64,
        uid,
        tokenserver_origin: Default::default(),
    };
    let (token, derived_secret) =
        tokenserver_auth::Tokenlib::get_token_and_derived_secret(plaintext, &shared_secret)
            .expect("Could not mint the token");

    let credentials = Credentials {
        id: token,
        key: Key::new(derived_secret.as_bytes(), hawk::DigestAlgorithm::Sha256)
            .expect("Could not build the hawk key"),
    };
    let header = RequestBuilder::new(method, TEST_HOST, port, path)
        .request()
        .make_header(&credentials)
        .expect("Could not sign the hawk request");
    format!("Hawk {}", header)
}

#[actix_rt::test]
async fn delete_all_accepts_a_tokenserver_minted_token() {
    let settings = get_test_settings();
    let app = init_app!(settings.clone()).await;

    let path = "/1.5/42/storage";
    let req = test::TestRequest::with_uri(path)
        .method(http::Method::DELETE)
        .insert_header((
            "Authorization",
            create_minted_hawk_header("DELETE", settings.port, path, 42),
        ))
        .insert_header(("Accept", "application/json"))
        .to_request();

    let sresp = app.call(req).await.expect("Could not get sresp");
    assert_eq!(
        sresp.response().status(),
        StatusCode::OK,
        "a token minted the way the deletion endpoint mints it must be accepted"
    );
}
