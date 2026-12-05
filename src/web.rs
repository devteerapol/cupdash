// หน้าเว็บแดชบอร์ด: ฝังไฟล์ใน web/ ลงใน binary ตอน compile (ไฟล์เดียวจบ ไม่ต้องคัดลอกโฟลเดอร์ตอน deploy)
use axum::{
    Router,
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
    routing::get,
};

use crate::Shared;

const INDEX: &str = include_str!("../web/index.html");
const CSS: &str = include_str!("../web/app.css");
const JS: &str = include_str!("../web/app.js");
const FAVICON: &str = include_str!("../web/favicon.svg");

// หน้าเว็บโหลดฟอนต์จาก Google Fonts เท่านั้น นอกนั้นต้องมาจากเซิร์ฟเวอร์นี้
const CSP: &str = "default-src 'self'; style-src 'self' https://fonts.googleapis.com; \
                   font-src https://fonts.gstatic.com; img-src 'self' data:; connect-src 'self'; \
                   frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

fn asset(body: &'static str, content_type: &'static str) -> Response {
    let mut res = body.into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    // ไฟล์เล็กและบีบอัดแล้ว -> ให้เบราว์เซอร์ตรวจใหม่ทุกครั้ง จะได้เวอร์ชันล่าสุดหลังอัปเดต
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    res
}

async fn index() -> Response {
    let mut res = asset(INDEX, "text/html; charset=utf-8");
    let h = res.headers_mut();
    h.insert("content-security-policy", HeaderValue::from_static(CSP));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    res
}

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/", get(index))
        .route("/app.css", get(|| async { asset(CSS, "text/css; charset=utf-8") }))
        .route("/app.js", get(|| async { asset(JS, "text/javascript; charset=utf-8") }))
        .route("/favicon.svg", get(|| async { asset(FAVICON, "image/svg+xml") }))
        .fallback(get(index))
}
