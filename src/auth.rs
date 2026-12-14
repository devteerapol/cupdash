// เข้าสู่ระบบเจ้าของด้วยรหัสผ่านเดียว (ADMIN_PASSWORD ใน .env)
// session เก็บในหน่วยความจำ (รีสตาร์ตแล้วต้อง login ใหม่) ผ่านคุกกี้ HttpOnly + SameSite=Strict
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use rand::RngCore;
use serde::Deserialize;
use serde_json::json;

use crate::Shared;

const COOKIE: &str = "cupdash_session";
const SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60);
const MAX_SESSIONS: usize = 200;

#[derive(Default)]
pub struct Sessions(Mutex<HashMap<String, Instant>>);

impl Sessions {
    fn create(&self) -> String {
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut map = self.0.lock().unwrap();
        if map.len() >= MAX_SESSIONS {
            // ทิ้ง session ที่ใกล้หมดอายุที่สุด
            if let Some(oldest) = map.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone()) {
                map.remove(&oldest);
            }
        }
        map.insert(token.clone(), Instant::now() + SESSION_TTL);
        token
    }

    fn valid(&self, token: &str) -> bool {
        let map = self.0.lock().unwrap();
        map.get(token).is_some_and(|exp| *exp > Instant::now())
    }

    fn remove(&self, token: &str) {
        self.0.lock().unwrap().remove(token);
    }

    fn sweep(&self) {
        let now = Instant::now();
        self.0.lock().unwrap().retain(|_, exp| *exp > now);
    }
}

pub fn spawn_session_sweeper(state: Shared) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(600));
        loop {
            tick.tick().await;
            state.sessions.sweep();
        }
    });
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.to_string())
}

/// เปรียบเทียบแบบใช้เวลาคงที่ (ไม่ให้เดารหัสผ่านจากเวลาตอบกลับ)
fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8;
    for (i, x) in a.iter().enumerate() {
        diff |= x ^ b.get(i % b.len().max(1)).copied().unwrap_or(0);
    }
    diff == 0
}

/// อยู่หลัง Cloudflare Tunnel (https) -> ใส่ Secure ให้คุกกี้
pub(crate) fn is_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"))
}

#[derive(Deserialize)]
pub struct LoginBody {
    password: String,
}

pub async fn login(State(state): State<Shared>, headers: HeaderMap, Json(body): Json<LoginBody>) -> Response {
    if !constant_eq(body.password.as_bytes(), state.admin_password.as_bytes()) {
        // หน่วงเวลาเมื่อรหัสผิด เพื่อชะลอการเดารหัสผ่าน
        tokio::time::sleep(Duration::from_millis(900)).await;
        tracing::warn!("[auth] รหัสผ่านไม่ถูกต้อง");
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "รหัสผ่านไม่ถูกต้อง" }))).into_response();
    }
    let token = state.sessions.create();
    let secure = if is_https(&headers) { "; Secure" } else { "" };
    let cookie = format!(
        "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
        SESSION_TTL.as_secs()
    );
    let mut res = Json(json!({ "ok": true })).into_response();
    res.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    res
}

pub async fn logout(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(token) = session_token(&headers) {
        state.sessions.remove(&token);
    }
    let mut res = Json(json!({ "ok": true })).into_response();
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("cupdash_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"),
    );
    res
}

pub async fn require_session(State(state): State<Shared>, req: Request, next: Next) -> Response {
    match session_token(req.headers()) {
        Some(token) if state.sessions.valid(&token) => next.run(req).await,
        _ => (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_eq_works() {
        assert!(constant_eq(b"secret-pass", b"secret-pass"));
        assert!(!constant_eq(b"secret-pas", b"secret-pass"));
        assert!(!constant_eq(b"secret-passx", b"secret-pass"));
        assert!(!constant_eq(b"", b"secret-pass"));
        assert!(!constant_eq(b"Secret-pass", b"secret-pass"));
    }
}
