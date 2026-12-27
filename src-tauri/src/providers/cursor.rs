use crate::credential_store;
use crate::cursor_safe_storage;
use crate::providers::types::{UsageSnapshot, UsageWindow};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const PROVIDER_ID: &str = "cursor";
const DISPLAY_NAME: &str = "Grok Build";
const OAUTH_CLIENT_ID: &str = "KbZUR41cY7W6zRSdpSUJ7I7mLYBKOCmB";

static CURSOR_FETCH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static AUTH_CACHE: Mutex<Option<(Option<String>, Option<String>)>> = Mutex::new(None);

fn state_db_path() -> Option<PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(
        PathBuf::from(appdata)
            .join("Cursor")
            .join("User")
            .join("globalStorage")
            .join("state.vscdb"),
    )
}

fn cached_auth() -> Option<(Option<String>, Option<String>)> {
    AUTH_CACHE.lock().ok()?.clone()
}

fn store_auth_cache(access: Option<String>, refresh: Option<String>) {
    if let Ok(mut guard) = AUTH_CACHE.lock() {
        *guard = Some((access, refresh));
    }
}

fn clear_auth_cache() {
    if let Ok(mut guard) = AUTH_CACHE.lock() {
        *guard = None;
    }
}

fn sqlite_ro_uri(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    format!("file:{normalized}?mode=ro")
}

fn open_state_db_readonly(path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(sqlite_ro_uri(path), flags)
        .or_else(|_| {
            Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
        })
        .map_err(|e| e.to_string())?;
    conn.busy_timeout(Duration::from_millis(1500))
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn decode_item_value(raw: String) -> Option<String> {
    let trimmed = raw.trim();
    let value = if trimmed.starts_with('"') {
        serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| trimmed.to_string())
    } else {
        trimmed.to_string()
    };
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

fn read_item(conn: &Connection, key: &str) -> Option<String> {
    if let Ok(s) = conn.query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |row| {
        row.get::<_, String>(0)
    }) {
        return decode_item_value(s);
    }
    let bytes: Vec<u8> = conn
        .query_row("SELECT value FROM ItemTable WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .ok()?;
    if bytes.len() >= 2 && bytes.iter().skip(1).step_by(2).all(|b| *b == 0) {
        let utf16: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return decode_item_value(String::from_utf16_lossy(&utf16));
    }
    decode_item_value(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_auth_from_db(path: &PathBuf) -> Result<(Option<String>, Option<String>), String> {
    if !path.exists() {
        return Ok((None, None));
    }
    // Query the live DB in place. Copying state.vscdb pulls the whole chat
    // store (often multiple GB) just to read two ItemTable rows.
    let result: Result<(Option<String>, Option<String>), String> = (|| {
        let conn = open_state_db_readonly(path)?;
        let access_raw = read_item(&conn, "cursorAuth/accessToken");
        let refresh_raw = read_item(&conn, "cursorAuth/refreshToken");
        // Cursor 3.27+ seals tokens with Electron safeStorage (`cursor-safe-storage:v1:`).
        let access = match access_raw {
            Some(raw) => Some(cursor_safe_storage::unwrap_token(&raw)?),
            None => None,
        };
        let refresh = match refresh_raw {
            Some(raw) => Some(cursor_safe_storage::unwrap_token(&raw)?),
            None => None,
        };
        Ok((access, refresh))
    })();
    match result {
        Ok((access, refresh)) => {
            if access.is_some() || refresh.is_some() {
                store_auth_cache(access.clone(), refresh.clone());
            }
            Ok((access, refresh))
        }
        Err(e) => {
            if let Some(cached) = cached_auth() {
                Ok(cached)
            } else {
                Err(format!(
                    "Failed to read Grok Build login from state DB: {e}"
                ))
            }
        }
    }
}

fn jwt_sub(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let padded = match payload.len() % 4 {
        2 => format!("{payload}=="),
        3 => format!("{payload}="),
        _ => payload.to_string(),
    };
    let decoded = base64_url_decode(&padded)?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    value
        .get("sub")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn base64_url_decode(input: &str) -> Option<Vec<u8>> {
    let mut s = input.replace('-', "+").replace('_', "/");
    while s.len() % 4 != 0 {
        s.push('=');
    }
    // Minimal decoder without extra crate
    fn decode_byte(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'=' {
            break;
        }
        let a = decode_byte(bytes[i])?;
        let b = decode_byte(bytes[i + 1])?;
        let c = if bytes[i + 2] == b'=' {
            0
        } else {
            decode_byte(bytes[i + 2])?
        };
        let d = if bytes[i + 3] == b'=' {
            0
        } else {
            decode_byte(bytes[i + 3])?
        };
        out.push((a << 2) | (b >> 4));
        if bytes[i + 2] != b'=' {
            out.push(((b & 0xf) << 4) | (c >> 2));
        }
        if bytes[i + 3] != b'=' {
            out.push(((c & 0x3) << 6) | d);
        }
        i += 4;
    }
    Some(out)
}

fn as_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_i64().map(|n| n as f64))
        .or_else(|| v.as_u64().map(|n| n as f64))
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

async fn refresh_access_token(refresh_token: &str) -> Result<Option<String>, String> {
    let client = reqwest::Client::builder()
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post("https://api2.cursor.sh/oauth/token")
        .header("Content-Type", "application/json")
        .header("User-Agent", "HeadRoom/0.1")
        .json(&serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": OAUTH_CLIENT_ID,
            "refresh_token": refresh_token,
        }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Token refresh HTTP {status}"));
    }
    if body.get("shouldLogout").and_then(|v| v.as_bool()) == Some(true) {
        return Ok(None);
    }
    Ok(body
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string()))
}

fn resolve_token(force_reread: bool) -> Result<(Option<String>, Option<String>), String> {
    if let Some(override_token) = credential_store::get_secret(PROVIDER_ID, "accessToken")? {
        return Ok((Some(override_token), None));
    }
    if !force_reread {
        if let Some(cached) = cached_auth() {
            return Ok(cached);
        }
    }
    let Some(path) = state_db_path() else {
        return Ok((None, None));
    };
    read_auth_from_db(&path)
}

fn session_cookie(token: &str) -> Option<String> {
    let sub = jwt_sub(token)?;
    Some(format!("WorkosCursorSessionToken={sub}::{token}"))
}

fn parse_usage_summary(body: &Value) -> UsageSnapshot {
    let mut windows = Vec::new();
    let plan = body
        .pointer("/individualUsage/plan")
        .cloned()
        .unwrap_or_else(|| Value::Null);
    let billing_end = body
        .get("billingCycleEnd")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let total = plan
        .get("totalPercentUsed")
        .and_then(as_f64)
        .or_else(|| body.get("totalPercentUsed").and_then(as_f64));
    let auto = plan.get("autoPercentUsed").and_then(as_f64);
    let api = plan.get("apiPercentUsed").and_then(as_f64);

    // Prefer Cursor Models / Other Models when they carry real usage.
    // If both are present but zero while total has usage, fall back to Included
    // (Cursor sometimes returns 0 for unused breakdown fields).
    let specific_nonzero =
        auto.map(|p| p > 0.0).unwrap_or(false) || api.map(|p| p > 0.0).unwrap_or(false);
    let use_specific = match (auto.is_some() || api.is_some(), specific_nonzero, total) {
        (false, _, _) => false,
        (true, true, _) => true,
        (true, false, Some(t)) if t > 0.0 => false,
        (true, false, _) => true,
    };

    if use_specific {
        if let Some(pct) = auto {
            windows.push(UsageWindow {
                id: "cursor_models".into(),
                label: "Grok Build Models".into(),
                used_percent: Some(pct.clamp(0.0, 100.0)),
                remaining_label: Some(format!("{:.0}% left", (100.0 - pct).clamp(0.0, 100.0))),
                resets_at: billing_end.clone(),
            });
        }
        if let Some(pct) = api {
            windows.push(UsageWindow {
                id: "other_models".into(),
                label: "Other Models".into(),
                used_percent: Some(pct.clamp(0.0, 100.0)),
                remaining_label: Some(format!("{:.0}% left", (100.0 - pct).clamp(0.0, 100.0))),
                resets_at: billing_end.clone(),
            });
        }
    } else if let Some(pct) = total {
        windows.push(UsageWindow {
            id: "total".into(),
            label: "Included".into(),
            used_percent: Some(pct.clamp(0.0, 100.0)),
            remaining_label: Some(format!("{:.0}% left", (100.0 - pct).clamp(0.0, 100.0))),
            resets_at: billing_end.clone(),
        });
    }

    if let Some(remaining) = plan.get("remaining").and_then(as_f64) {
        let limit = plan.get("limit").and_then(as_f64);
        let remaining_label = match limit {
            Some(limit) if limit > 0.0 => {
                format!("${:.2} / ${:.0} left", remaining / 100.0, limit / 100.0)
            }
            _ => format!("${:.2} left", remaining / 100.0),
        };
        windows.push(UsageWindow {
            id: "credits".into(),
            label: "Credits".into(),
            used_percent: None,
            remaining_label: Some(remaining_label),
            resets_at: billing_end.clone(),
        });
    }

    if let Some(on_demand) = body.pointer("/individualUsage/onDemand") {
        if on_demand.get("enabled").and_then(|v| v.as_bool()) != Some(false) {
            let used = on_demand.get("used").and_then(as_f64);
            let limit = on_demand.get("limit").and_then(as_f64);
            let remaining = on_demand.get("remaining").and_then(as_f64);
            let used_percent = match (used, limit) {
                (Some(u), Some(l)) if l > 0.0 => Some((u / l) * 100.0),
                _ => None,
            };
            let remaining_label = match (used, limit) {
                (Some(u), Some(l)) => Some(format!("${:.2} / ${:.0}", u / 100.0, l / 100.0)),
                (Some(u), None) => Some(format!("${:.2} on-demand spent", u / 100.0)),
                (None, _) => remaining.map(|r| format!("${:.2} on-demand left", r / 100.0)),
            };
            if used_percent.is_some() || remaining_label.is_some() {
                windows.push(UsageWindow {
                    id: "on_demand".into(),
                    label: "On-Demand".into(),
                    used_percent: used_percent.map(|p| p.clamp(0.0, 100.0)),
                    remaining_label,
                    resets_at: billing_end.clone(),
                });
            }
        }
    }

    if windows.is_empty() {
        return UsageSnapshot::error(
            PROVIDER_ID,
            DISPLAY_NAME,
            "Connected, but usage-summary shape was unrecognized. Grok Build may have changed their API.",
        );
    }

    UsageSnapshot::ok(PROVIDER_ID, DISPLAY_NAME, windows)
}

fn epoch_ms_to_rfc3339(raw: &Value) -> Option<String> {
    let ms = raw
        .as_i64()
        .or_else(|| raw.as_u64().map(|n| n as i64))
        .or_else(|| raw.as_str().and_then(|s| s.parse().ok()))
        .or_else(|| raw.as_f64().map(|n| n as i64))?;
    chrono::DateTime::from_timestamp_millis(ms).map(|d| d.to_rfc3339())
}

fn credit_balance(body: &Value) -> Option<f64> {
    const KEYS: &[&str] = &[
        "balance",
        "creditBalance",
        "remaining",
        "remainingCredits",
        "available",
        "amount",
        "credits",
        "totalBalance",
        "grantBalance",
    ];
    for key in KEYS {
        if let Some(n) = body.get(*key).and_then(as_f64) {
            return Some(n);
        }
        if let Some(n) = body.pointer(&format!("/{key}/balance")).and_then(as_f64) {
            return Some(n);
        }
    }
    None
}

fn parse_period_usage(
    period: &Value,
    grants: Option<&Value>,
    prepaid: Option<&Value>,
) -> UsageSnapshot {
    let mut windows = Vec::new();
    let plan = period.get("planUsage").cloned().unwrap_or(Value::Null);
    let billing_end = period
        .get("billingCycleEnd")
        .and_then(epoch_ms_to_rfc3339)
        .or_else(|| {
            period
                .get("billingCycleEnd")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });

    let total = plan.get("totalPercentUsed").and_then(as_f64);
    let auto = plan.get("autoPercentUsed").and_then(as_f64);
    let api = plan.get("apiPercentUsed").and_then(as_f64);
    let specific_nonzero =
        auto.map(|p| p > 0.0).unwrap_or(false) || api.map(|p| p > 0.0).unwrap_or(false);
    let use_specific = match (auto.is_some() || api.is_some(), specific_nonzero, total) {
        (false, _, _) => false,
        (true, true, _) => true,
        (true, false, Some(t)) if t > 0.0 => false,
        (true, false, _) => true,
    };

    if use_specific {
        if let Some(pct) = auto {
            windows.push(UsageWindow {
                id: "cursor_models".into(),
                label: "Grok Build Models".into(),
                used_percent: Some(pct.clamp(0.0, 100.0)),
                remaining_label: Some(format!("{:.0}% left", (100.0 - pct).clamp(0.0, 100.0))),
                resets_at: billing_end.clone(),
            });
        }
        if let Some(pct) = api {
            windows.push(UsageWindow {
                id: "other_models".into(),
                label: "Other Models".into(),
                used_percent: Some(pct.clamp(0.0, 100.0)),
                remaining_label: Some(format!("{:.0}% left", (100.0 - pct).clamp(0.0, 100.0))),
                resets_at: billing_end.clone(),
            });
        }
    } else if let Some(pct) = total {
        windows.push(UsageWindow {
            id: "total".into(),
            label: "Included".into(),
            used_percent: Some(pct.clamp(0.0, 100.0)),
            remaining_label: Some(format!("{:.0}% left", (100.0 - pct).clamp(0.0, 100.0))),
            resets_at: billing_end.clone(),
        });
    }

    let grant_balance = grants.and_then(credit_balance).unwrap_or(0.0);
    let prepaid_balance = prepaid.and_then(credit_balance).unwrap_or(0.0);
    let remaining_cents = plan.get("remaining").and_then(as_f64);
    let limit_cents = plan.get("limit").and_then(as_f64);
    if grant_balance > 0.0 || prepaid_balance > 0.0 {
        let left = (grant_balance + prepaid_balance).floor().max(0.0);
        windows.push(UsageWindow {
            id: "credits".into(),
            label: "Credits".into(),
            used_percent: None,
            remaining_label: Some(format!("{left:.0} credits left")),
            resets_at: billing_end.clone(),
        });
    } else if let Some(remaining) = remaining_cents {
        let remaining_label = match limit_cents {
            Some(limit) if limit > 0.0 => {
                format!("${:.2} / ${:.0} left", remaining / 100.0, limit / 100.0)
            }
            _ => format!("${:.2} left", remaining / 100.0),
        };
        windows.push(UsageWindow {
            id: "credits".into(),
            label: "Credits".into(),
            used_percent: None,
            remaining_label: Some(remaining_label),
            resets_at: billing_end.clone(),
        });
    }

    if let Some(spend) = period.get("spendLimitUsage") {
        let remaining = spend.get("individualRemaining").and_then(as_f64);
        let limit = spend.get("individualLimit").and_then(as_f64);
        if remaining.is_some() || limit.is_some() {
            let used_percent = match (remaining, limit) {
                (Some(r), Some(l)) if l > 0.0 => Some(((l - r) / l) * 100.0),
                _ => None,
            };
            let remaining_label = match (remaining, limit) {
                (Some(r), Some(l)) => Some(format!("${:.2} / ${:.0}", (l - r) / 100.0, l / 100.0)),
                (Some(r), None) => Some(format!("${:.2} on-demand left", r / 100.0)),
                _ => None,
            };
            windows.push(UsageWindow {
                id: "on_demand".into(),
                label: "On-Demand".into(),
                used_percent: used_percent.map(|p| p.clamp(0.0, 100.0)),
                remaining_label,
                resets_at: billing_end.clone(),
            });
        }
    }

    if windows.is_empty() {
        return UsageSnapshot::error(
            PROVIDER_ID,
            DISPLAY_NAME,
            "Connected, but period usage shape was unrecognized. Grok Build may have changed their API.",
        );
    }
    UsageSnapshot::ok(PROVIDER_ID, DISPLAY_NAME, windows)
}

async fn post_dashboard(token: &str, method: &str, body: &Value) -> Result<(u16, Value), String> {
    let client = reqwest::Client::builder()
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post(format!(
            "https://api2.cursor.sh/aiserver.v1.DashboardService/{method}"
        ))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("User-Agent", "HeadRoom/0.1")
        .json(body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let parsed = response.json::<Value>().await.unwrap_or(Value::Null);
    Ok((status, parsed))
}

async fn fetch_dashboard_snapshot(token: &str) -> Result<UsageSnapshot, (u16, String)> {
    let (status, period) = post_dashboard(
        token,
        "GetCurrentPeriodUsage",
        &serde_json::json!({"personalScope": true}),
    )
    .await
    .map_err(|e| (0, e))?;
    if status == 401 || status == 403 {
        return Err((status, "unauthorized".into()));
    }
    if !(200..300).contains(&status) {
        return Err((status, format!("HTTP {status}")));
    }
    let grants = post_dashboard(token, "GetCreditGrantsBalance", &serde_json::json!({}))
        .await
        .ok()
        .and_then(|(s, body)| {
            if (200..300).contains(&s) {
                Some(body)
            } else {
                None
            }
        });
    let prepaid = post_dashboard(token, "GetComplatCreditBalance", &serde_json::json!({}))
        .await
        .ok()
        .and_then(|(s, body)| {
            if (200..300).contains(&s) {
                Some(body)
            } else {
                None
            }
        });
    Ok(parse_period_usage(
        &period,
        grants.as_ref(),
        prepaid.as_ref(),
    ))
}

async fn fetch_with_token(token: &str) -> Result<(u16, String), String> {
    let cookie = session_cookie(token)
        .ok_or_else(|| "Could not derive Grok Build session cookie from token".to_string())?;
    let client = reqwest::Client::builder()
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .get("https://cursor.com/api/usage-summary")
        .header("Cookie", cookie)
        .header("User-Agent", "HeadRoom/0.1")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    let body_text = response.text().await.map_err(|e| e.to_string())?;
    Ok((status, body_text))
}

fn snapshot_from_http(status: u16, body_text: &str) -> UsageSnapshot {
    if status == 401 || status == 403 {
        return UsageSnapshot::needs_auth(
            PROVIDER_ID,
            DISPLAY_NAME,
            "Grok Build session expired. Sign in again in Grok Build or update the token in Settings.",
        );
    }
    if !(200..300).contains(&status) {
        return UsageSnapshot::error(
            PROVIDER_ID,
            DISPLAY_NAME,
            &format!(
                "HTTP {status}: {}",
                body_text.chars().take(200).collect::<String>()
            ),
        );
    }
    match serde_json::from_str::<Value>(body_text) {
        Ok(body) => parse_usage_summary(&body),
        Err(e) => UsageSnapshot::error(
            PROVIDER_ID,
            DISPLAY_NAME,
            &format!("Invalid JSON from usage-summary: {e}"),
        ),
    }
}

async fn fetch_after_refresh(refresh: &str) -> Option<UsageSnapshot> {
    match refresh_access_token(refresh).await {
        Ok(Some(new_token)) => {
            let cached_refresh = cached_auth().and_then(|(_, r)| r);
            store_auth_cache(
                Some(new_token.clone()),
                cached_refresh.or_else(|| Some(refresh.to_string())),
            );
            Some(snapshot_for_token(&new_token).await)
        }
        Ok(None) => {
            clear_auth_cache();
            Some(UsageSnapshot::needs_auth(
                PROVIDER_ID,
                DISPLAY_NAME,
                "Grok Build refresh token revoked. Sign in again in Grok Build.",
            ))
        }
        Err(_) => None,
    }
}

pub async fn fetch() -> UsageSnapshot {
    // Serialize Grok Build fetches — flyout + top bar share one process.
    let _guard = CURSOR_FETCH_LOCK.lock().await;

    let (access, refresh) = match resolve_token(false) {
        Ok(t) => t,
        Err(e) => return UsageSnapshot::error(PROVIDER_ID, DISPLAY_NAME, &e),
    };

    let Some(access) = access else {
        return UsageSnapshot::needs_auth(
            PROVIDER_ID,
            DISPLAY_NAME,
            "Open Grok Build and sign in, or paste an access token in Settings.",
        );
    };

    let first = snapshot_for_token(&access).await;
    if first.status != "needs_auth" {
        return first;
    }

    if let Some(ref refresh) = refresh {
        if let Some(snapshot) = fetch_after_refresh(refresh).await {
            return snapshot;
        }
    }
    // Grok Build may have written new tokens during restart — one extra DB read.
    if let Ok((Some(access2), refresh2)) = resolve_token(true) {
        if access2 != access {
            let retry = snapshot_for_token(&access2).await;
            if retry.status != "needs_auth" {
                return retry;
            }
            if let Some(ref refresh2) = refresh2 {
                if let Some(snapshot) = fetch_after_refresh(refresh2).await {
                    return snapshot;
                }
            }
            return retry;
        }
    }
    first
}

async fn snapshot_for_token(token: &str) -> UsageSnapshot {
    match fetch_dashboard_snapshot(token).await {
        Ok(snapshot) if snapshot.status == "ok" => snapshot,
        Err((401, _)) | Err((403, _)) => UsageSnapshot::needs_auth(
            PROVIDER_ID,
            DISPLAY_NAME,
            "Grok Build session expired. Sign in again in Grok Build or update the token in Settings.",
        ),
        _ => match fetch_with_token(token).await {
            Ok((status, body)) => snapshot_from_http(status, &body),
            Err(e) => UsageSnapshot::error(PROVIDER_ID, DISPLAY_NAME, &e),
        },
    }
}
