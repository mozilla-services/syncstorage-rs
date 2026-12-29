use std::{cell::RefCell, collections::BTreeMap, env, marker::PhantomData, rc::Rc, sync::Arc};

use actix_web::{
    Error,
    dev::{Service, ServiceRequest, ServiceResponse, Transform},
};
use backtrace::Backtrace;
use cadence::{CountedExt, StatsdClient};
use futures::{FutureExt, future::LocalBoxFuture};
use futures_util::future::{Ready, ok};
use sentry::{Hub, protocol::Event};

use crate::{ReportableError, Taggable};

/// Downcast an actix [`Error`] to whichever of the two error types matches.
///
/// Two types rather than one because a single App can mount more than one
/// family of handlers: `build_app!` serves syncstorage (`ApiError`) and
/// tokenserver (`TokenserverError`) from the same process.
fn reportable<E, E2>(error: &Error) -> Option<&dyn ReportableError>
where
    E: ReportableError + actix_web::ResponseError + 'static,
    E2: ReportableError + actix_web::ResponseError + 'static,
{
    error
        .as_error::<E>()
        .map(|e| e as &dyn ReportableError)
        .or_else(|| error.as_error::<E2>().map(|e| e as &dyn ReportableError))
}

/// The metrics client for a reportable error: errors of the second type use
/// the second client when one is set, so they keep their own statsd prefix.
fn metrics_for<'a, E>(
    error: &Error,
    metrics: &'a StatsdClient,
    second_metrics: Option<&'a StatsdClient>,
) -> &'a StatsdClient
where
    E: actix_web::ResponseError + 'static,
{
    match second_metrics {
        Some(second) if error.as_error::<E>().is_none() => second,
        _ => metrics,
    }
}

#[derive(Clone)]
pub struct SentryWrapper<E, E2 = E> {
    metrics: Arc<StatsdClient>,
    second_metrics: Option<Arc<StatsdClient>>,
    phantom: PhantomData<(E, E2)>,
    sentry_enabled: bool,
    backtrace_enabled: bool,
}

impl<E, E2> SentryWrapper<E, E2> {
    pub fn new(metrics: Arc<StatsdClient>) -> Self {
        let sentry_enabled = env::var("SENTRY_DSN").is_ok_and(|dsn| !dsn.is_empty());
        let backtrace_enabled = env::var("RUST_BACKTRACE").is_ok_and(|v| v == "1" || v == "full");

        Self {
            metrics,
            second_metrics: None,
            phantom: PhantomData,
            sentry_enabled,
            backtrace_enabled,
        }
    }

    /// Metrics client for errors of the second type, e.g. tokenserver's own
    /// `syncstorage.tokenserver` prefix when tokenserver runs in this App.
    pub fn with_second_metrics(mut self, second_metrics: Option<Arc<StatsdClient>>) -> Self {
        self.second_metrics = second_metrics;
        self
    }
}

impl<S, B, E, E2> Transform<S, ServiceRequest> for SentryWrapper<E, E2>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    S::Future: 'static,
    E: ReportableError + actix_web::ResponseError + 'static,
    E2: ReportableError + actix_web::ResponseError + 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type Transform = SentryWrapperMiddleware<S, E, E2>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(SentryWrapperMiddleware {
            service: Rc::new(RefCell::new(service)),
            metrics: self.metrics.clone(),
            second_metrics: self.second_metrics.clone(),
            phantom: PhantomData,
            sentry_enabled: self.sentry_enabled,
            backtrace_enabled: self.backtrace_enabled,
        })
    }
}

#[derive(Debug)]
pub struct SentryWrapperMiddleware<S, E, E2 = E> {
    service: Rc<RefCell<S>>,
    metrics: Arc<StatsdClient>,
    second_metrics: Option<Arc<StatsdClient>>,
    phantom: PhantomData<(E, E2)>,
    sentry_enabled: bool,
    backtrace_enabled: bool,
}

impl<S, B, E, E2> Service<ServiceRequest> for SentryWrapperMiddleware<S, E, E2>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error>,
    S::Future: 'static,
    E: ReportableError + actix_web::ResponseError + 'static,
    E2: ReportableError + actix_web::ResponseError + 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    actix_web::dev::forward_ready!(service);

    fn call(&self, sreq: ServiceRequest) -> Self::Future {
        // Set up the hub to add request data to events
        let hub = Hub::new_from_top(Hub::main());
        let _ = hub.push_scope();
        let sentry_request = sentry_request_from_http(&sreq);
        hub.configure_scope(|scope| {
            scope.add_event_processor(Box::new(move |event| process_event(event, &sentry_request)))
        });

        // get the tag information
        let metrics = self.metrics.clone();
        let second_metrics = self.second_metrics.clone();
        let sentry_enabled = self.sentry_enabled;
        let backtrace_enabled = self.backtrace_enabled;
        let tags = sreq.get_tags();
        let extras = sreq.get_extras();

        let fut = self.service.call(sreq);

        async move {
            let response: Self::Response = match fut.await {
                Ok(response) => response,
                Err(error) => {
                    let reportable_err = reportable::<E, E2>(&error);
                    if let Some(reportable_err) = reportable_err {
                        // if it's not reportable, and we have access to the metrics, record it as a metric.
                        if !reportable_err.is_sentry_event() {
                            // The error (e.g. VapidErrorKind::InvalidKey(String)) might be too cardinal,
                            // but we may need that information to debug a production issue. We can
                            // add an info here, temporarily turn on info level debugging on a given server,
                            // capture it, and then turn it off before we run out of money.
                            maybe_emit_metrics(
                                metrics_for::<E>(&error, &metrics, second_metrics.as_deref()),
                                reportable_err,
                            );
                            debug!("Sentry: Not reporting error (service error): {:?}", error);
                            return Err(error);
                        }
                    };
                    debug!("Reporting error to Sentry (service error): {}", error);

                    let mut event = event_from_actix_error(&error, reportable_err);
                    // Add in the tags from the request
                    event.tags.extend(tags);
                    event.extra.extend(extras);

                    if sentry_enabled {
                        let event_id = hub.capture_event(event);
                        trace!("event_id = {}", event_id);
                    } else {
                        // log if Sentry is not configured
                        log_event(&event, reportable_err, backtrace_enabled);
                    }
                    return Err(error);
                }
            };
            // Check for errors inside the response
            if let Some(error) = response.response().error() {
                let reportable_err = reportable::<E, E2>(error);
                if let Some(reportable_err) = reportable_err
                    && !reportable_err.is_sentry_event()
                {
                    maybe_emit_metrics(
                        metrics_for::<E>(error, &metrics, second_metrics.as_deref()),
                        reportable_err,
                    );
                    debug!("Not reporting error (service error): {:?}", error);
                    return Ok(response);
                }
                debug!("Reporting error to Sentry (response error): {}", error);

                let event = event_from_actix_error(error, reportable_err);

                if sentry_enabled {
                    let event_id = hub.capture_event(event);
                    trace!("event_id = {}", event_id);
                } else {
                    // log if Sentry is not configured
                    log_event(&event, reportable_err, backtrace_enabled);
                }
            }
            Ok(response)
        }
        .boxed_local()
    }
}

/// Emit metrics when a [ReportableError::metric_label] is returned
fn maybe_emit_metrics(metrics: &StatsdClient, err: &dyn ReportableError) {
    let Some(label) = err.metric_label() else {
        return;
    };
    debug!("Sending error to metrics: {:?}", err);
    let mut builder = metrics.incr_with_tags(label);
    let tags = err.tags();
    for (key, val) in &tags {
        builder = builder.with_tag(key, val);
    }
    builder.send();
}

/// Request headers whose values may contain credentials or user-identifying
/// data and so must not be recorded on Sentry events. Compared case-insensitively.
const REDACTED_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "x-client-state",
    "x-keyid",
    "x-forwarded-for",
];

/// Placeholder substituted for the value of a [`REDACTED_HEADERS`] header.
const REDACTED_HEADER_VALUE: &str = "[redacted]";

/// Return the header value to record on a Sentry event, substituting a
/// placeholder for headers whose values may carry credentials or
/// user-identifying data.
fn sentry_header_value(name: &str, value: &str) -> String {
    if REDACTED_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
        REDACTED_HEADER_VALUE.to_owned()
    } else {
        value.to_owned()
    }
}

/// Redact sensitive request-header values on a Sentry event in place.
///
/// Intended to be called from a `before_send` hook so that every event is
/// scrubbed before transmission — regardless of where it originates — not only
/// requests built by [`sentry_request_from_http`].
pub fn scrub_event_request_headers(event: &mut Event<'static>) {
    if let Some(request) = event.request.as_mut() {
        for (name, value) in request.headers.iter_mut() {
            if REDACTED_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
                *value = REDACTED_HEADER_VALUE.to_owned();
            }
        }
    }
}

/// Build a Sentry request struct from the HTTP request
fn sentry_request_from_http(request: &ServiceRequest) -> sentry::protocol::Request {
    sentry::protocol::Request {
        url: format!(
            "{}://{}{}",
            request.connection_info().scheme(),
            request.connection_info().host(),
            request.uri()
        )
        .parse()
        .ok(),
        method: Some(request.method().to_string()),
        headers: request
            .headers()
            .iter()
            .map(|(k, v)| {
                let name = k.as_str();
                (
                    name.to_owned(),
                    sentry_header_value(name, v.to_str().unwrap_or_default()),
                )
            })
            .collect(),
        ..Default::default()
    }
}

/// Add request data to a Sentry event
#[allow(clippy::unnecessary_wraps)]
fn process_event(
    mut event: Event<'static>,
    request: &sentry::protocol::Request,
) -> Option<Event<'static>> {
    if event.request.is_none() {
        event.request = Some(request.clone());
    }

    // TODO: Use ServiceRequest::match_pattern for the event transaction.
    //       Coming in Actix v3.

    Some(event)
}

/// Convert Actix errors into a Sentry event. ReportableError is handled
/// explicitly so the event can include a backtrace and source error
/// information.
fn event_from_actix_error(
    error: &actix_web::Error,
    reportable: Option<&dyn ReportableError>,
) -> sentry::protocol::Event<'static> {
    match reportable {
        // Use our error and associated backtrace for the event
        Some(reportable_err) => event_from_error(reportable_err),
        // Fallback to the Actix error: it is none of our error types, so there
        // is no backtrace or tag/extra data to pull out of it.
        None => sentry::event_from_error(error),
    }
}

/// Custom `sentry::event_from_error` for `ReportableError`
///
/// `std::error::Error` doesn't support backtraces, thus `sentry::event_from_error`
/// doesn't either. This function works against `ReportableError` instead to
/// extract backtraces, etc. from it and its chain of `reportable_source's.
///
/// A caveat of this function is that it cannot extract
/// `ReportableError`s/backtraces, etc. that occur in a chain after a
/// `std::error::Error` occurs: as `std::error::Error::source` only allows
/// downcasting to a concrete type, not `dyn ReportableError`.
pub fn event_from_error(
    mut reportable_err: &dyn ReportableError,
) -> sentry::protocol::Event<'static> {
    let mut exceptions = vec![];
    let mut tags = BTreeMap::new();
    let mut extra = BTreeMap::new();

    // Gather reportable_source()'s for their backtraces, etc
    loop {
        exceptions.push(exception_from_reportable_error(reportable_err));
        for (k, v) in reportable_err.tags() {
            // NOTE: potentially overwrites other tags/extras from this chain
            tags.insert(k.to_owned(), v);
        }
        for (k, v) in reportable_err.extras() {
            extra.insert(k.to_owned(), v);
        }
        reportable_err = match reportable_err.reportable_source() {
            Some(reportable_err) => reportable_err,
            None => break,
        };
    }

    // Then fallback to source() for remaining Errors
    let mut source = reportable_err.reportable_source();
    while let Some(err) = source {
        exceptions.push(exception_from_reportable_error(err));
        source = err.reportable_source();
    }

    exceptions.reverse();
    sentry::protocol::Event {
        exception: exceptions.into(),
        level: sentry::protocol::Level::Error,
        tags,
        extra,
        ..Default::default()
    }
}

/// Custom `exception_from_error` support function for `ReportableError`
///
/// Based moreso on sentry_failure's `exception_from_single_fail`. Includes a
/// stacktrace if available.
pub fn exception_from_reportable_error(err: &dyn ReportableError) -> sentry::protocol::Exception {
    let dbg = format!("{err:?}");
    sentry::protocol::Exception {
        ty: sentry::parse_type_from_debug(&dbg).to_owned(),
        value: Some(err.to_string()),
        stacktrace: resolved_backtrace(err)
            .as_ref()
            .map(sentry_backtrace::backtrace_to_stacktrace)
            .unwrap_or_default(),
        ..Default::default()
    }
}

/// Log the error event instead when Sentry is not configured.
fn log_event(
    event: &sentry::protocol::Event<'static>,
    reportable: Option<&dyn ReportableError>,
    backtrace_enabled: bool,
) {
    let first_exception = event.exception.last();
    let error_type = first_exception.map_or("UnknownError", |e| e.ty.as_str());
    let error_value = first_exception
        .and_then(|e| e.value.as_deref())
        .unwrap_or("No error message");

    let backtrace = if backtrace_enabled {
        reportable
            .and_then(resolved_backtrace)
            .map(|bt| format!("\n{bt:?}"))
            .unwrap_or_default()
    } else {
        String::new()
    };

    let url = event
        .request
        .as_ref()
        .and_then(|r| r.url.as_ref())
        .map(|u| loggable_path(u.path()))
        .unwrap_or_default();
    let method = event
        .request
        .as_ref()
        .and_then(|r| r.method.as_deref())
        .unwrap_or("");
    error!(
        error_type,
        tags = ?event.tags,
        extra = ?event.extra,
        url,
        method,
        "{}{}",
        error_value,
        backtrace
    );
}

/// The request path to log: no query string, and the user id segment of
/// `/1.5/{uid}/...` and `/1.0/users/{fxa_uid}/...` replaced with a placeholder.
fn loggable_path(path: &str) -> String {
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let mut segments: Vec<&str> = path.split('/').collect();
    let placeholder = match segments.as_slice() {
        ["", "1.5", uid, ..] if !uid.is_empty() => Some((2, "{uid}")),
        ["", "1.0", "users", uid, ..] if !uid.is_empty() => Some((3, "{fxa_uid}")),
        _ => None,
    };
    if let Some((i, placeholder)) = placeholder {
        segments[i] = placeholder;
    }
    segments.join("/")
}

/// Return a resolved `Backtrace` from `ReportableError`.
///
/// `Backtrace::resolve` requires mutability so this clones the original `Backtrace`.
fn resolved_backtrace(err: &dyn ReportableError) -> Option<Backtrace> {
    let mut backtrace = err.backtrace().cloned();
    if let Some(backtrace) = &mut backtrace {
        backtrace.resolve();
    }
    backtrace
}

#[cfg(test)]
mod tests {
    use backtrace::Backtrace;

    use cadence::{NopMetricSink, StatsdClient};

    use super::{
        REDACTED_HEADER_VALUE, loggable_path, metrics_for, reportable, scrub_event_request_headers,
        sentry_header_value,
    };
    use crate::ReportableError;

    /// Stands in for `ApiError`: reportable, so it would reach Sentry.
    #[derive(Debug)]
    struct FirstError;

    impl std::fmt::Display for FirstError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("first")
        }
    }
    impl actix_web::ResponseError for FirstError {}
    impl ReportableError for FirstError {
        fn backtrace(&self) -> Option<&Backtrace> {
            None
        }
        fn is_sentry_event(&self) -> bool {
            true
        }
    }

    /// Stands in for `TokenserverError`: a routine error that should be counted
    /// as a metric rather than reported, like the 401 from an expired token.
    #[derive(Debug)]
    struct SecondError;

    impl std::fmt::Display for SecondError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("second")
        }
    }
    impl actix_web::ResponseError for SecondError {}
    impl ReportableError for SecondError {
        fn backtrace(&self) -> Option<&Backtrace> {
            None
        }
        fn is_sentry_event(&self) -> bool {
            false
        }
        fn metric_label(&self) -> Option<&str> {
            Some("second.error")
        }
    }

    #[test]
    fn reportable_finds_an_error_of_the_second_type() {
        let error = actix_web::Error::from(SecondError);

        // Naming only one type sends every error of the other straight to
        // Sentry and drops its metric.
        assert!(reportable::<FirstError, FirstError>(&error).is_none());

        let found = reportable::<FirstError, SecondError>(&error)
            .expect("SecondError should be found as the second type");
        assert!(!found.is_sentry_event());
        assert_eq!(found.metric_label(), Some("second.error"));
    }

    #[test]
    fn metrics_for_uses_the_second_client_for_the_second_type() {
        let first = StatsdClient::from_sink("first", NopMetricSink);
        let second = StatsdClient::from_sink("second", NopMetricSink);

        let error = actix_web::Error::from(SecondError);
        let picked = metrics_for::<FirstError>(&error, &first, Some(&second));
        assert!(std::ptr::eq(picked, &second));
        // Without a second client, everything stays on the first
        let picked = metrics_for::<FirstError>(&error, &first, None);
        assert!(std::ptr::eq(picked, &first));

        let error = actix_web::Error::from(FirstError);
        let picked = metrics_for::<FirstError>(&error, &first, Some(&second));
        assert!(std::ptr::eq(picked, &first));
    }

    #[test]
    fn reportable_finds_an_error_of_the_first_type() {
        let error = actix_web::Error::from(FirstError);
        let found =
            reportable::<FirstError, SecondError>(&error).expect("FirstError should be found");
        assert!(found.is_sentry_event());
        assert_eq!(found.metric_label(), None);
    }

    #[test]
    fn before_send_scrub_redacts_request_headers() {
        use sentry::protocol::{Event, Request};

        let mut headers = std::collections::BTreeMap::new();
        headers.insert("Authorization".to_owned(), "Bearer secret".to_owned());
        headers.insert("X-KeyID".to_owned(), "kid-value".to_owned());
        headers.insert("content-type".to_owned(), "application/json".to_owned());

        let mut event = Event {
            request: Some(Request {
                headers,
                ..Default::default()
            }),
            ..Default::default()
        };
        scrub_event_request_headers(&mut event);

        let headers = event.request.unwrap().headers;
        assert_eq!(headers["Authorization"], REDACTED_HEADER_VALUE);
        assert_eq!(headers["X-KeyID"], REDACTED_HEADER_VALUE);
        assert_eq!(headers["content-type"], "application/json");
    }

    #[test]
    fn sensitive_header_values_are_redacted() {
        // Sensitive headers are redacted regardless of case.
        for name in [
            "authorization",
            "Authorization",
            "Cookie",
            "X-KeyID",
            "x-client-state",
            "X-Forwarded-For",
        ] {
            assert_eq!(
                sentry_header_value(name, "sensitive-value"),
                REDACTED_HEADER_VALUE,
                "expected `{name}` to be redacted"
            );
        }
    }

    #[test]
    fn loggable_path_redacts_the_storage_uid() {
        assert_eq!(
            loggable_path("/1.5/12345/storage/bookmarks/abc"),
            "/1.5/{uid}/storage/bookmarks/abc"
        );
        assert_eq!(
            loggable_path("/1.5/12345/info/collections"),
            "/1.5/{uid}/info/collections"
        );
        assert_eq!(loggable_path("/1.5/12345"), "/1.5/{uid}");
        assert_eq!(loggable_path("/1.5/"), "/1.5/");
    }

    #[test]
    fn loggable_path_drops_the_query_string() {
        assert_eq!(
            loggable_path("/1.5/12345/storage/history?full=1&newer=1700000000.00"),
            "/1.5/{uid}/storage/history"
        );
        assert_eq!(loggable_path("/1.0/sync/1.5?duration=100"), "/1.0/sync/1.5");
    }

    #[test]
    fn loggable_path_redacts_the_fxa_uid() {
        assert_eq!(
            loggable_path("/1.0/users/0123456789abcdef0123456789abcdef/storage"),
            "/1.0/users/{fxa_uid}/storage"
        );
    }

    #[test]
    fn loggable_path_keeps_paths_without_a_uid() {
        for path in [
            "/1.0/sync/1.5",
            "/1.0/webhooks/fxa/events",
            "/__heartbeat__",
            "/__lbheartbeat__",
            "/",
            "",
        ] {
            assert_eq!(loggable_path(path), path);
        }
    }

    #[test]
    fn ordinary_header_values_pass_through() {
        assert_eq!(
            sentry_header_value("content-type", "application/json"),
            "application/json"
        );
        assert_eq!(sentry_header_value("user-agent", "Firefox"), "Firefox");
    }
}
