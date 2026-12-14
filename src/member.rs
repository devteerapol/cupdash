// ระบบสมาชิกของแอปผู้ใช้ CupCare (/api/member/*)
// - สมัครสมาชิก / เข้าสู่ระบบด้วยอีเมล + รหัสผ่าน (เก็บรหัสผ่านแบบ Argon2id)
// - session เก็บใน PostgreSQL (เก็บเฉพาะ SHA-256 ของ token) ส่งให้เบราว์เซอร์ผ่านคุกกี้ HttpOnly
//   -> รีสตาร์ตเซิร์ฟเวอร์แล้วสมาชิกยังไม่หลุดจากระบบ
// - QR Code สำหรับเครื่องรับแก้ว: มือถือสร้างเองได้โดยไม่ต้องใช้เน็ต (แบบเดียวกับ OTP)
//   token = HMAC-SHA256(รหัสลับ QR ของสมาชิก, ช่วงเวลา 30 วินาที) แปลงเป็น 8 ตัวอักษร
//   รหัสลับอยู่เฉพาะในมือถือที่เข้าสู่ระบบแล้วกับเซิร์ฟเวอร์ -> ปลอม QR จากรหัสสมาชิกไม่ได้
//   ต้องตรงกับ src/utils/qrToken.js ของแอปผู้ใช้
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use argon2::{
    Argon2, PasswordHash, PasswordHasher, PasswordVerifier,
    password_hash::SaltString,
};
use axum::{
    Extension, Json, Router,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rand::RngCore;
use serde::Deserialize;
use serde_json::json;
use sqlx::PgPool;

use sha2::{Digest, Sha256};

use crate::{
    Shared, auth,
    cupcare::{POINTS_PER_CUP, cors_layer, db_err_response, sha256_hex},
};

const COOKIE: &str = "cupcare_member";
const SESSION_DAYS: i32 = 30;
/// ช่วงเวลาของ QR token (วินาที)
const QR_STEP_SECS: u64 = 30;
/// รับ token ย้อนหลังได้ 6 ช่วง (3 นาที — หน้าเว็บแจ้งผู้ใช้ว่า "QR มีอายุ 3 นาที") และล่วงหน้า 1 ช่วง เผื่อนาฬิกามือถือเร็ว
const QR_STEPS_BACK: u64 = 6;
const QR_STEPS_AHEAD: u64 = 1;
/// รายการที่แลกแก้วเสร็จแล้วนานกว่านี้ จะตอบเป็น "expired" เพื่อให้หน้าเว็บออก QR ใหม่ แทนการแสดงผลเดิมซ้ำ
const COMPLETED_VISIBLE_SECS: f64 = 600.0;
const PASSWORD_MIN: usize = 10;
const PASSWORD_MAX: usize = 128;
/// ตัวอักษรของ QR token / รหัสสมาชิก (ไม่มี 0 O 1 I ที่อ่านสับสน) — 32 ตัวพอดี จึงสุ่มได้ไม่เอนเอียง
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// ตาราง/คอลัมน์เพิ่มเติมของระบบสมาชิก (เรียกจาก cupcare::init_database)
pub const SCHEMA_SQL: &str = r#"
ALTER TABLE users ADD COLUMN IF NOT EXISTS password_hash TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS users_email_lower_key ON users (lower(email)) WHERE email IS NOT NULL;

CREATE TABLE IF NOT EXISTS member_sessions (
  token_hash TEXT PRIMARY KEY,
  user_id    TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS member_sessions_user_idx ON member_sessions (user_id);

-- รหัสลับสำหรับสร้าง QR ในมือถือ (hex 64 ตัว) สร้างให้ตอนสมัคร หรือครั้งแรกที่ขอข้อมูลสมาชิก
ALTER TABLE users ADD COLUMN IF NOT EXISTS qr_secret TEXT;
-- ตาราง QR ที่เซิร์ฟเวอร์ออกให้ (แบบเดิม) ไม่ใช้แล้ว — เก็บแค่ token อายุ 3 นาที ลบได้ปลอดภัย
DROP TABLE IF EXISTS member_qr_tokens;
"#;

/// สมาชิกที่เข้าสู่ระบบแล้ว (ใส่ลงใน request โดย require_member)
#[derive(Clone)]
pub struct Member {
    pub user_id: String,
}

// ---------- Helpers ----------

pub fn random_code(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| CODE_ALPHABET[usize::from(*b) % CODE_ALPHABET.len()] as char).collect()
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

/// token ของช่วงเวลา `step` (8 ตัวอักษรจาก CODE_ALPHABET)
fn qr_token_at(secret: &[u8], step: u64) -> String {
    let mac = hmac_sha256(secret, &step.to_be_bytes());
    mac[..8].iter().map(|b| CODE_ALPHABET[usize::from(*b) % CODE_ALPHABET.len()] as char).collect()
}

fn qr_token_matches(secret_hex: &str, token: &str, now_secs: u64) -> bool {
    let Ok(secret) = hex::decode(secret_hex) else {
        return false;
    };
    let now = now_secs / QR_STEP_SECS;
    let mut matched = false;
    for step in now.saturating_sub(QR_STEPS_BACK)..=now + QR_STEPS_AHEAD {
        // ตรวจครบทุกช่วงเสมอ (ไม่หยุดกลางทาง) เวลาตอบจึงไม่บอกว่าตรงช่วงไหน
        matched |= qr_token_at(&secret, step) == token;
    }
    matched
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn new_qr_secret() -> String {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    hex::encode(raw)
}

/// รหัสลับ QR ของสมาชิก (สร้างให้ถ้ายังไม่มี) — ส่งให้มือถือใน /api/state
pub async fn qr_secret(pool: &PgPool, user_id: &str) -> Result<Option<String>, sqlx::Error> {
    // อัปเดตเฉพาะตอนยังไม่มีรหัส: trigger real-time ของตาราง users จะได้ไม่ทำงานทุกครั้งที่โหลดข้อมูล
    sqlx::query("UPDATE users SET qr_secret = $2 WHERE id = $1 AND qr_secret IS NULL")
        .bind(user_id)
        .bind(new_qr_secret())
        .execute(pool)
        .await?;
    let row: Option<(Option<String>,)> = sqlx::query_as("SELECT qr_secret FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.and_then(|(s,)| s))
}

fn valid_code(s: &str) -> bool {
    (6..=16).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn valid_email(email: &str) -> bool {
    if !(3..=254).contains(&email.len()) || email.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    match email.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty() && !domain.contains('@') && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
        }
        None => false,
    }
}

fn read_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

fn session_hash(headers: &HeaderMap) -> Option<String> {
    read_cookie(headers, COOKIE)
        .filter(|t| t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(sha256_hex)
}

/// SameSite=Lax: ใช้ได้ทั้งแบบโดเมนเดียวกันและแยกซับโดเมน (เช่น cupcare.x.com กับ api.x.com) แต่กันการยิงข้ามเว็บ
fn member_cookie(headers: &HeaderMap, value: &str, max_age: i64) -> HeaderValue {
    let secure = if auth::is_https(headers) { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{COOKIE}={value}; Path=/api; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}"
    ))
    .expect("cookie header")
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn hash_password(password: String) -> Option<String> {
    tokio::task::spawn_blocking(move || {
        let mut salt = [0u8; 16];
        rand::rng().fill_bytes(&mut salt);
        let salt = SaltString::encode_b64(&salt).ok()?;
        Argon2::default().hash_password(password.as_bytes(), &salt).ok().map(|h| h.to_string())
    })
    .await
    .ok()
    .flatten()
}

async fn verify_password(password: String, hash: String) -> bool {
    tokio::task::spawn_blocking(move || {
        PasswordHash::new(&hash).is_ok_and(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
    })
    .await
    .unwrap_or(false)
}

// ---------- Middleware ----------

/// ต้องเข้าสู่ระบบสมาชิกก่อน — ไม่ผ่านตอบ 401 (หน้าเว็บจะพาไปหน้าเข้าสู่ระบบ)
pub async fn require_member(State(state): State<Shared>, mut req: Request, next: Next) -> Response {
    let Some(hash) = session_hash(req.headers()) else {
        return error(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let row: Result<Option<(String,)>, sqlx::Error> =
        sqlx::query_as("SELECT user_id FROM member_sessions WHERE token_hash = $1 AND expires_at > now()")
            .bind(&hash)
            .fetch_optional(&state.pool)
            .await;
    match row {
        Ok(Some((user_id,))) => {
            req.extensions_mut().insert(Member { user_id });
            next.run(req).await
        }
        Ok(None) => error(StatusCode::UNAUTHORIZED, "unauthorized"),
        Err(e) => db_err_response(e),
    }
}

// ---------- สมัคร / เข้าสู่ระบบ / ออกจากระบบ ----------

#[derive(Deserialize, Default)]
#[serde(default)]
struct LoginBody {
    email: String,
    password: String,
    /// มีชื่อ = สมัครสมาชิกใหม่, ไม่มี = เข้าสู่ระบบ
    name: Option<String>,
}

async fn register(pool: &PgPool, email: &str, password: String, name: &str) -> Result<String, Response> {
    let name = name.trim();
    let len = name.chars().count();
    if len == 0 || len > 60 || name.chars().any(char::is_control) {
        return Err(error(StatusCode::BAD_REQUEST, "กรุณากรอกชื่อที่แสดง (ไม่เกิน 60 ตัวอักษร)"));
    }
    let short_name: String = name.split_whitespace().next().unwrap_or(name).chars().take(30).collect();
    let hash = hash_password(password)
        .await
        .ok_or_else(|| error(StatusCode::INTERNAL_SERVER_ERROR, "สมัครสมาชิกไม่สำเร็จ กรุณาลองใหม่"))?;

    // ON CONFLICT ครอบทั้งรหัสสมาชิกซ้ำ (สุ่มใหม่) และอีเมลซ้ำ (แจ้งผู้ใช้)
    for _ in 0..5 {
        let user_id = format!("CC-{}", random_code(8));
        let res = sqlx::query(
            r#"INSERT INTO users (id, name, short_name, email, password_hash, qr_secret)
               VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING"#,
        )
        .bind(&user_id)
        .bind(name)
        .bind(&short_name)
        .bind(email)
        .bind(&hash)
        .bind(new_qr_secret())
        .execute(pool)
        .await
        .map_err(db_err_response)?;
        if res.rows_affected() == 1 {
            tracing::info!("[member] สมัครสมาชิกใหม่ {user_id}");
            return Ok(user_id);
        }
        let taken: Option<(i32,)> = sqlx::query_as("SELECT 1 FROM users WHERE lower(email) = $1")
            .bind(email)
            .fetch_optional(pool)
            .await
            .map_err(db_err_response)?;
        if taken.is_some() {
            return Err(error(StatusCode::CONFLICT, "อีเมลนี้มีบัญชีแล้ว กรุณาเข้าสู่ระบบ"));
        }
    }
    Err(error(StatusCode::INTERNAL_SERVER_ERROR, "สมัครสมาชิกไม่สำเร็จ กรุณาลองใหม่"))
}

async fn authenticate(pool: &PgPool, email: &str, password: String) -> Result<String, Response> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT id, password_hash FROM users WHERE lower(email) = $1")
            .bind(email)
            .fetch_optional(pool)
            .await
            .map_err(db_err_response)?;
    if let Some((user_id, Some(hash))) = row {
        if verify_password(password, hash).await {
            return Ok(user_id);
        }
    }
    // หน่วงเวลาเมื่อเข้าสู่ระบบไม่สำเร็จ เพื่อชะลอการเดารหัสผ่าน (ไม่บอกว่าอีเมลมีอยู่หรือไม่)
    tokio::time::sleep(Duration::from_millis(900)).await;
    Err(error(StatusCode::UNAUTHORIZED, "อีเมลหรือรหัสผ่านไม่ถูกต้อง"))
}

async fn login(State(state): State<Shared>, headers: HeaderMap, Json(body): Json<LoginBody>) -> Response {
    let email = body.email.trim().to_lowercase();
    if !valid_email(&email) {
        return error(StatusCode::BAD_REQUEST, "รูปแบบอีเมลไม่ถูกต้อง");
    }
    if !(PASSWORD_MIN..=PASSWORD_MAX).contains(&body.password.chars().count()) {
        return error(StatusCode::BAD_REQUEST, "รหัสผ่านต้องยาว 10–128 ตัวอักษร");
    }
    let result = match body.name.as_deref() {
        Some(name) => register(&state.pool, &email, body.password, name).await,
        None => authenticate(&state.pool, &email, body.password).await,
    };
    let user_id = match result {
        Ok(id) => id,
        Err(res) => return res,
    };

    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let token = hex::encode(raw);
    if let Err(e) = sqlx::query(
        r#"INSERT INTO member_sessions (token_hash, user_id, expires_at)
           VALUES ($1, $2, now() + make_interval(days => $3))"#,
    )
    .bind(sha256_hex(&token))
    .bind(&user_id)
    .bind(SESSION_DAYS)
    .execute(&state.pool)
    .await
    {
        return db_err_response(e);
    }

    let mut res = no_store(Json(json!({ "ok": true, "userId": user_id })).into_response());
    res.headers_mut().insert(
        header::SET_COOKIE,
        member_cookie(&headers, &token, i64::from(SESSION_DAYS) * 24 * 60 * 60),
    );
    res
}

async fn logout(State(state): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(hash) = session_hash(&headers) {
        if let Err(e) = sqlx::query("DELETE FROM member_sessions WHERE token_hash = $1")
            .bind(hash)
            .execute(&state.pool)
            .await
        {
            return db_err_response(e);
        }
    }
    let mut res = Json(json!({ "ok": true })).into_response();
    res.headers_mut().insert(header::SET_COOKIE, member_cookie(&headers, "", 0));
    res
}

// ---------- QR Code สำหรับเครื่องรับแก้ว ----------

#[derive(Deserialize, Default)]
#[serde(default)]
struct QrQuery {
    token: String,
}

/// สถานะของ QR token: waiting / verified / completed / cancelled / expired
/// (หน้าเว็บใช้ตรวจซ้ำเผื่อพลาดเหตุการณ์จาก SSE เช่นตอนเน็ตหลุด)
async fn qr_status(
    State(state): State<Shared>,
    Extension(member): Extension<Member>,
    Query(q): Query<QrQuery>,
) -> Response {
    if !valid_code(&q.token) {
        return error(StatusCode::BAD_REQUEST, "invalid token");
    }

    let session: Result<Option<(String, String, String, Option<String>, Option<i32>, Option<i32>, bool)>, sqlx::Error> =
        sqlx::query_as(
            r#"SELECT s.id, s.status, s.machine_id, m.name, s.quantity, c.points_earned,
                      (s.finished_at IS NOT NULL AND s.finished_at < now() - make_interval(secs => $3)) AS stale
                 FROM machine_sessions s
                 LEFT JOIN machines m ON m.id = s.machine_id
                 LEFT JOIN cup_returns c ON c.session_id = s.id
                WHERE s.user_id = $1 AND s.token = $2"#,
        )
        .bind(&member.user_id)
        .bind(&q.token)
        .bind(COMPLETED_VISIBLE_SECS)
        .fetch_optional(&state.pool)
        .await;

    let body = match session {
        Err(e) => return db_err_response(e),
        Ok(Some((session_id, status, machine_id, machine_name, quantity, points, stale))) => json!({
            "token": q.token,
            "sessionId": session_id,
            "status": if stale { "expired" } else { status.as_str() },
            "machineId": machine_id,
            "machineName": machine_name,
            "quantity": quantity,
            "pointsEarned": points.or(quantity.map(|n| n * POINTS_PER_CUP)),
        }),
        // ยังไม่ถูกสแกน: ยังอยู่ในอายุ 3 นาทีหรือไม่
        Ok(None) => match qr_token_valid(&state.pool, &member.user_id, &q.token).await {
            Ok(true) => json!({ "token": q.token, "status": "waiting" }),
            Ok(false) => json!({ "token": q.token, "status": "expired" }),
            Err(e) => return db_err_response(e),
        },
    };
    no_store(Json(body).into_response())
}

/// ใช้ตอนเครื่องสแกน: token นี้สร้างจากรหัสลับ QR ของสมาชิกคนนี้ และยังอยู่ในอายุ 3 นาที
pub async fn qr_token_valid(pool: &PgPool, user_id: &str, token: &str) -> Result<bool, sqlx::Error> {
    let row: Option<(Option<String>,)> = sqlx::query_as("SELECT qr_secret FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await?;
    Ok(row
        .and_then(|(secret,)| secret)
        .is_some_and(|secret| qr_token_matches(&secret, token, now_secs())))
}

/// ลบ session ที่หมดอายุทุก 10 นาที
pub fn spawn_sweeper(pool: PgPool) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(600));
        loop {
            tick.tick().await;
            let res = sqlx::query("DELETE FROM member_sessions WHERE expires_at < now()").execute(&pool).await;
            if let Err(e) = res {
                tracing::warn!("[member] ลบ session ที่หมดอายุไม่สำเร็จ: {e}");
            }
        }
    });
}

pub fn routes(state: Shared) -> Router<Shared> {
    let protected = Router::new()
        .route("/qr", get(qr_status))
        .route_layer(middleware::from_fn_with_state(state, require_member));
    Router::new()
        .route("/login", post(login))
        .route("/logout", post(logout))
        .merge(protected)
        .layer(cors_layer())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_validation() {
        assert!(valid_email("a@b.co"));
        assert!(valid_email("first.last+tag@example.ac.th"));
        assert!(!valid_email("no-at.example.com"));
        assert!(!valid_email("@example.com"));
        assert!(!valid_email("a@b"));
        assert!(!valid_email("a@@b.com"));
        assert!(!valid_email("a b@c.com"));
        assert!(!valid_email("a@.com"));
    }

    #[test]
    fn random_codes_are_valid_qr_tokens() {
        for _ in 0..100 {
            let code = random_code(8);
            assert!(valid_code(&code), "{code}");
        }
    }

    #[test]
    fn hmac_matches_rfc4231() {
        // RFC 4231 test case 2
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(hex::encode(mac), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        // คีย์ยาวกว่า 1 block (RFC 4231 test case 6)
        let mac = hmac_sha256(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First");
        assert_eq!(hex::encode(mac), "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54");
    }

    /// ค่าเดียวกับ tests/qrToken.test.js ของแอปผู้ใช้ — สองฝั่งต้องคำนวณ token ได้ตรงกัน
    #[test]
    fn qr_token_matches_app() {
        let secret = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let bytes = hex::decode(secret).unwrap();
        assert_eq!(qr_token_at(&bytes, 59_999_999), "ATRKG2YA");
    }

    #[test]
    fn qr_token_window() {
        let secret = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let bytes = hex::decode(secret).unwrap();
        let now = 1_800_000_000u64;
        let step = now / QR_STEP_SECS;
        let current = qr_token_at(&bytes, step);
        assert!(qr_token_matches(secret, &current, now));
        // สร้างไว้ 3 นาทีก่อน ยังใช้ได้ / เก่ากว่านั้นใช้ไม่ได้
        assert!(qr_token_matches(secret, &qr_token_at(&bytes, step - 6), now));
        assert!(!qr_token_matches(secret, &qr_token_at(&bytes, step - 7), now));
        // นาฬิกามือถือเร็ว 1 ช่วงยังใช้ได้ / 2 ช่วงไม่ได้
        assert!(qr_token_matches(secret, &qr_token_at(&bytes, step + 1), now));
        assert!(!qr_token_matches(secret, &qr_token_at(&bytes, step + 2), now));
        // รหัสลับของคนอื่น
        let other = "ff".repeat(32);
        assert!(!qr_token_matches(&other, &current, now));
        assert!(valid_code(&current));
    }

    #[test]
    fn cookie_reader_finds_member_cookie() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("a=1; cupcare_member=abc; b=2"));
        assert_eq!(read_cookie(&h, COOKIE), Some("abc"));
        assert_eq!(read_cookie(&h, "missing"), None);
    }

    #[test]
    fn password_hash_roundtrip() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let hash = hash_password("correct horse battery".into()).await.unwrap();
            assert!(hash.starts_with("$argon2id$"));
            assert!(verify_password("correct horse battery".into(), hash.clone()).await);
            assert!(!verify_password("wrong password!!".into(), hash).await);
        });
    }
}
