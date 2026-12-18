//! Optional same-origin hosting. Only serve the public files listed here.
use crate::rooms::Rooms;
use axum::{
    Router,
    http::{StatusCode, header},
    routing::get,
};
use std::{env, path::PathBuf};

const ASSETS: &[(&str, &str, &str)] = &[
    ("/", "index.html", "text/html; charset=utf-8"),
    ("/index.html", "index.html", "text/html; charset=utf-8"),
    ("/admin", "admin.html", "text/html; charset=utf-8"),
    ("/admin.html", "admin.html", "text/html; charset=utf-8"),
    ("/admin.css", "admin.css", "text/css; charset=utf-8"),
    ("/admin.js", "admin.js", "text/javascript; charset=utf-8"),
    ("/app.js", "app.js", "text/javascript; charset=utf-8"),
    ("/styles.css", "styles.css", "text/css; charset=utf-8"),
];

pub fn is_asset(path: &str) -> bool {
    ASSETS.iter().any(|&(route, _, _)| route == path)
}

pub fn routes() -> Router<Rooms> {
    let root = env::var_os("RTP_FRONTEND_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "../frontend".into());
    let mut router = Router::new();
    for &(route, name, mime) in ASSETS {
        let path = root.join(name);
        router = router.route(
            route,
            get(move || async move {
                let bytes = tokio::fs::read(path)
                    .await
                    .map_err(|_| StatusCode::NOT_FOUND)?;
                Ok::<_, StatusCode>((
                    [
                        (header::CONTENT_TYPE, mime),
                        (header::CACHE_CONTROL, "no-cache"),
                    ],
                    bytes,
                ))
            }),
        );
    }
    router
}
