//! TikTok LIVE through the Streamlabs Desktop service.

pub mod auth;

use crate::i18n::tr;
use crate::twitch::http::{self, Body, Options, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

const API: &str = "https://streamlabs.com/api/v5/slobs/tiktok";
// Intentional parity with Streamlabs Desktop. The service uses this UA for compatibility.
const OPTIONS: Options<'static> = Options {
    user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) StreamlabsDesktop/1.17.0 Chrome/122.0.6261.156 Electron/29.3.1 Safari/537.36",
    follow_redirects: false,
};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Token(String);

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub username: String,
    pub open_id: String,
    pub token: Token,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    #[serde(alias = "Manual")]
    Manual,
    #[serde(alias = "Streamlabs")]
    Streamlabs,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub mode: Mode,
    pub title: String,
    pub category_id: String,
    pub category_name: String,
    pub adult_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PendingEnd {
    pub open_id: String,
    pub stream_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Approved,
    LegacyManual,
    Denied,
    Reconnect,
    Unknown,
}

impl Access {
    pub fn allows_start(self) -> bool {
        matches!(self, Self::Approved | Self::Unknown)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Info {
    reason: Option<i32>,
    can_be_live: Option<bool>,
    user: Option<User>,
    application_status: Option<Application>,
    categories: Option<Vec<Category>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct User {
    username: String,
    display_name: String,
    open_id: String,
}

#[derive(Deserialize)]
struct Application {
    status: Option<String>,
}

impl Info {
    pub fn access(&self) -> Access {
        match self.reason {
            Some(-1) => Access::Reconnect,
            Some(2) => Access::LegacyManual,
            Some(0) => Access::Denied,
            _ if self.can_be_live == Some(false) => Access::Denied,
            Some(1) => Access::Approved,
            _ => Access::Unknown,
        }
    }

    pub fn rejected(&self) -> bool {
        self.application_status.as_ref().and_then(|a| a.status.as_deref()) == Some("rejected")
    }
}

#[derive(Clone, Deserialize)]
pub struct Category {
    pub full_name: String,
    pub game_mask_id: String,
}

pub struct Stream {
    pub id: String,
    pub server: String,
    pub key: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Network,
    Auth,
    Forbidden,
    AlreadyLive,
    RateLimited,
    Http(u16),
    InvalidResponse,
}

impl Error {
    pub fn creation_uncertain(self) -> bool {
        matches!(self, Self::Network | Self::InvalidResponse | Self::Http(500..=599))
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Network => tr("No se pudo conectar con Streamlabs.", "Couldn't connect to Streamlabs."),
            Self::Auth => tr("Vuelve a conectar tu cuenta de TikTok.", "Reconnect your TikTok account."),
            Self::Forbidden => tr(
                "Esta cuenta no tiene permiso para emitir con Streamlabs.",
                "This account can't go LIVE through Streamlabs.",
            ),
            Self::AlreadyLive => tr(
                "Ya hay un directo en TikTok. Finalízalo en LIVE Center.",
                "You are already LIVE on TikTok. End it in LIVE Center.",
            ),
            Self::RateLimited => tr(
                "Streamlabs recibió demasiadas solicitudes. Espera y vuelve a intentarlo.",
                "Streamlabs received too many requests. Wait and try again.",
            ),
            Self::Http(_) | Self::InvalidResponse => tr(
                "Streamlabs devolvió una respuesta inesperada.",
                "Streamlabs returned an unexpected response.",
            ),
        }
    }
}

fn error(response: &Response) -> Error {
    let value: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    let code = value
        .pointer("/data/code")
        .or_else(|| value.get("code"))
        .and_then(Value::as_str);
    match (response.status, code) {
        (401, _) | (_, Some("access_token_invalid")) => Error::Auth,
        (_, Some("user_already_live")) => Error::AlreadyLive,
        (403, _) | (_, Some("scope_not_authorized")) => Error::Forbidden,
        (429, _) | (_, Some("rate_limit_exceeded")) => Error::RateLimited,
        (status, _) => Error::Http(status),
    }
}

fn payload(response: Response) -> Result<Value, Error> {
    if !response.ok() {
        return Err(error(&response));
    }
    let mut value: Value = response.json().map_err(|_| Error::InvalidResponse)?;
    if value.get("success") == Some(&Value::Bool(false)) {
        return Err(match error(&response) {
            Error::Http(_) => Error::InvalidResponse,
            known => known,
        });
    }
    if value.get("data").is_some_and(Value::is_object) {
        return Ok(std::mem::take(&mut value["data"]));
    }
    Ok(value)
}

fn scalar_id(value: &Value) -> Option<String> {
    match value {
        Value::String(id) if !id.trim().is_empty() => Some(id.clone()),
        Value::Number(id) => Some(id.to_string()),
        _ => None,
    }
}

pub fn info(token: &Token) -> Result<Info, Error> {
    fetch_info(token, "")
}

fn fetch_info(token: &Token, query: &str) -> Result<Info, Error> {
    serde_json::from_value(payload(request(token, "GET", &format!("/info{query}"), Body::None)?)?)
        .map_err(|_| Error::InvalidResponse)
}

pub fn search_categories(token: &Token, query: &str) -> Result<Vec<Category>, Error> {
    let query: String = query.trim().chars().take(25).collect();
    let query = format!("?category={}", http::encode(&query));
    let mut results = fetch_info(token, &query)?.categories.unwrap_or_default();
    results.retain(|c| !c.game_mask_id.is_empty() && !c.full_name.is_empty());
    results.truncate(20);
    Ok(results)
}

pub fn start(token: &Token, settings: &Settings) -> Result<Stream, Error> {
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else {
        "linux"
    };
    let title = settings.title.trim();
    let fields = [
        ("title", if title.is_empty() { "TikTok Live" } else { title }),
        ("device_platform", platform),
        ("category", settings.category_id.as_str()),
        ("audience_type", if settings.adult_only { "1" } else { "0" }),
    ];
    let boundary = crate::youtube::pkce::random_state();
    let bytes = multipart(&fields, &boundary);
    parse_stream(payload(request(
        token,
        "POST",
        "/stream/start",
        Body::Multipart { boundary, bytes },
    )?)?)
}

fn multipart(fields: &[(&str, &str)], boundary: &str) -> Vec<u8> {
    let mut body = String::new();
    for (name, value) in fields {
        use std::fmt::Write;
        write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .unwrap();
    }
    body.push_str(&format!("--{boundary}--\r\n"));
    body.into_bytes()
}

fn parse_stream(value: Value) -> Result<Stream, Error> {
    let id = value.get("id").and_then(scalar_id).ok_or(Error::InvalidResponse)?;
    let server = value["rtmp"].as_str().unwrap_or_default().trim().to_owned();
    let key = value["key"].as_str().unwrap_or_default().trim().to_owned();
    // Keep the ID even if credentials are missing so the caller can close the room.
    Ok(Stream { id, server, key })
}

pub fn end(token: &Token, id: &str) -> Result<(), Error> {
    let path = format!("/stream/{}/end", http::encode(id));
    let response = request(token, "POST", &path, Body::None)?;
    let value: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    if response.status == 404 || value.pointer("/data/code").and_then(Value::as_str) == Some("stream_already_ended") {
        return Ok(());
    }
    if !response.ok() || value.get("success") == Some(&Value::Bool(false)) {
        return Err(error(&response));
    }
    Ok(())
}

fn request(token: &Token, method: &str, path: &str, body: Body<'_>) -> Result<Response, Error> {
    let authorization = format!("Bearer {}", token.0);
    http::request_with_options(
        method,
        &format!("{API}{path}"),
        &[("Authorization", &authorization)],
        body,
        OPTIONS,
    )
    .map_err(|_| Error::Network)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn live_access_distinguishes_manual_and_an_explicit_gate() {
        for (data, expected) in [
            (json!({"reason":1}), Access::Approved),
            (json!({"reason":1,"can_be_live":false}), Access::Denied),
            (json!({"reason":2,"can_be_live":false}), Access::LegacyManual),
            (json!({"reason":-1}), Access::Reconnect),
            (json!({}), Access::Unknown),
        ] {
            assert_eq!(serde_json::from_value::<Info>(data).unwrap().access(), expected);
        }
    }

    #[test]
    fn room_id_survives_missing_credentials_and_token_is_redacted() {
        assert_eq!(parse_stream(json!({"id":123})).unwrap().id, "123");
        assert_eq!(format!("{:?}", Token("secret".into())), "<redacted>");
    }

    #[test]
    fn multipart_keeps_empty_category() {
        assert_eq!(
            multipart(&[("category", ""), ("title", "Café")], "test"),
            b"--test\r\nContent-Disposition: form-data; name=\"category\"\r\n\r\n\r\n--test\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nCaf\xc3\xa9\r\n--test--\r\n",
        );
    }

    #[test]
    fn old_profiles_keep_manual_rtmp_and_mode_changes_preserve_credentials() {
        use crate::config::{Config, Platform};
        let mut profile = serde_json::to_value(Config::default()).unwrap();
        let profile_map = profile.as_object_mut().unwrap();
        profile_map.remove("tiktok");
        profile_map.remove("tiktok_settings");
        profile_map.remove("tiktok_pending_end");
        let mut config: Config = serde_json::from_value(profile).unwrap();
        let dest = config
            .destinations
            .iter_mut()
            .find(|dest| dest.platform == Platform::TikTok)
            .unwrap();
        dest.key = "manual-key".into();
        dest.server = "rtmps://example.org/live".into();
        assert_eq!(config.tiktok_settings.mode, Mode::Manual);
        assert!(config.destination_ready(config.primary_destination(Platform::TikTok).unwrap()));

        config.tiktok_settings.mode = Mode::Streamlabs;
        assert!(!config.destination_ready(config.primary_destination(Platform::TikTok).unwrap()));
        config.tiktok = Some(Account {
            username: "test".into(),
            open_id: "owner".into(),
            token: Token("token".into()),
        });
        assert!(config.destination_ready(config.primary_destination(Platform::TikTok).unwrap()));
        let restored: Config = serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap();
        assert_eq!(restored.tiktok_settings.mode, Mode::Streamlabs);
        assert_eq!(restored.primary_destination(Platform::TikTok).unwrap().key, "manual-key");
        assert_eq!(restored.tiktok.unwrap().open_id, "owner");
    }
}
