use super::*;
use axum::{
    extract::Request,
    http::{Method, header},
    middleware::Next,
    routing::get,
};

pub(super) fn routes() -> Router<Db> {
    Router::new()
        .route(
            "/",
            get(|| async { axum::response::Html(include_str!("../../web/index.html")) }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../web/app.js"),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../web/style.css"),
                )
            }),
        )
}

// Apply to the entire API, including routes that are not exposed in the dashboard.
pub(super) async fn guard(req: Request, next: Next, addr: SocketAddrV4) -> Response {
    let headers = req.headers();
    let host = addr.to_string();
    let expected = if addr.port() == 80 {
        "127.0.0.1"
    } else {
        host.as_str()
    };
    let origin = format!("http://{expected}");
    let browser = headers.contains_key(header::ORIGIN) || headers.contains_key("sec-fetch-site");
    if headers
        .get(header::HOST)
        .is_none_or(|v| v != expected && v != host.as_str())
        || headers
            .get(header::ORIGIN)
            .is_some_and(|v| v != origin.as_str())
        || (browser
            && req.method() != Method::GET
            && (headers
                .get("x-stack-request")
                .is_none_or(|v| v != "dashboard")
                || headers
                    .get(header::ORIGIN)
                    .is_none_or(|v| v != origin.as_str())))
    {
        return ApiError(StatusCode::FORBIDDEN, "invalid local request").into_response();
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
            .parse()
            .unwrap(),
    );
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    res
}
