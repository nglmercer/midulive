use super::{Account, Error, Info, OPTIONS, Token, scalar_id};
use crate::i18n::tr;
use crate::twitch::http::{self, Body};
use crate::youtube::{api::query_params, pkce};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub struct Authorization {
    listener: TcpListener,
    verifier: String,
    pub url: String,
}

impl Authorization {
    pub fn new() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let verifier = pkce::random_bytes::<64>()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let challenge = pkce::base64url(&pkce::sha256(verifier.as_bytes()));
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        let url = format!(
            "https://streamlabs.com/slobs/login?_={timestamp}&skip_splash=true&external=electron&tiktok&force_verify&origin=slobs&port={port}&code_challenge={challenge}&code_flow=true"
        );
        Ok(Self { listener, verifier, url })
    }

    pub fn finish(self, cancel: &AtomicBool) -> Result<(Account, Info), &'static str> {
        let deadline = Instant::now() + Duration::from_secs(600);
        let port = self.listener.local_addr().map_err(|_| loopback_error())?.port();
        while !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
            match self.listener.accept() {
                Ok((mut stream, _)) => match read_request(&mut stream, cancel).and_then(|request| callback(&request, port)) {
                    Some(Ok(code)) => {
                        drop(self.listener);
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let result = exchange(&code, &self.verifier);
                        reply(
                            &mut stream,
                            if result.is_ok() {
                                tr(
                                    "Cuenta vinculada. Ya puedes volver a Midulive.",
                                    "Account connected. You can return to Midulive.",
                                )
                            } else {
                                tr(
                                    "No se pudo vincular la cuenta. Vuelve a Midulive para reintentar.",
                                    "Couldn't connect the account. Return to Midulive to try again.",
                                )
                            },
                        );
                        return result.map_err(Error::message);
                    }
                    Some(Err(())) => {
                        let message = tr("Se rechazó la autorización de TikTok.", "TikTok authorization was declined.");
                        reply(&mut stream, message);
                        return Err(message);
                    }
                    None => reply(&mut stream, "Midulive"),
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(60)),
                Err(_) => return Err(loopback_error()),
            }
        }
        Err(tr(
            "El inicio de sesión se canceló o caducó.",
            "Sign-in was cancelled or timed out.",
        ))
    }
}

pub fn loopback_error() -> &'static str {
    tr(
        "No se pudo abrir la conexión local para TikTok.",
        "Couldn't open the local connection for TikTok.",
    )
}

fn read_request(stream: &mut TcpStream, cancel: &AtomicBool) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_millis(250))).ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut request = Vec::new();
    let mut buf = [0; 1024];
    while request.len() < 8192 && Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => request.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
            Err(_) => break,
        }
        if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
            return String::from_utf8(request[..end].to_vec()).ok();
        }
    }
    None
}

fn callback(request: &str, port: u16) -> Option<Result<String, ()>> {
    let mut lines = request.lines();
    let mut parts = lines.next()?.split_ascii_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let target = parts.next()?;
    if !target.starts_with("/?") || parts.next()? != "HTTP/1.1" || parts.next().is_some() {
        return None;
    }
    let mut hosts = lines.filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("Host").then(|| value.trim())
    });
    let host = hosts.next()?;
    if (host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}")) || hosts.next().is_some() {
        return None;
    }
    let params = query_params(target);
    let unique = |name: &str| {
        let mut values = params.iter().filter(|(key, _)| key == name).map(|(_, value)| value.as_str());
        let first = values.next()?;
        values.next().is_none().then_some(first)
    };
    match unique("success")? {
        "true" => {
            let code = unique("code")?;
            (!code.is_empty() && code.len() <= 2048 && !code.chars().any(char::is_control)).then(|| Ok(code.to_owned()))
        }
        "false" if unique("reason").is_some() => Some(Err(())),
        _ => None,
    }
}

fn reply(stream: &mut TcpStream, message: &str) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
        message.len()
    );
}

fn exchange(code: &str, verifier: &str) -> Result<(Account, Info), Error> {
    let url = format!(
        "https://streamlabs.com/api/v5/slobs/auth/data?code_verifier={}&code={}",
        http::encode(verifier),
        http::encode(code),
    );
    let response = http::request_with_options("GET", &url, &[("X-Requested-With", "XMLHttpRequest")], Body::None, OPTIONS)
        .map_err(|_| Error::Network)?;
    if !response.ok() {
        return Err(super::error(&response));
    }
    let value: Value = response.json().map_err(|_| Error::InvalidResponse)?;
    let data = &value["data"];
    if value["success"] != true || data["platform"].as_str().is_some_and(|name| name != "tiktok") {
        return Err(Error::Auth);
    }
    let token = data["oauth_token"]
        .as_str()
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(Error::InvalidResponse)?;
    let token = Token(token.into());
    let info = super::info(&token)?;
    let user = info.user.as_ref();
    let username = user
        .map(|u| u.display_name.as_str())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| user.map(|u| u.username.as_str()).filter(|name| !name.trim().is_empty()))
        .or_else(|| data["platform_username"].as_str())
        .unwrap_or("TikTok")
        .to_owned();
    let open_id = scalar_id(&data["platform_id"])
        .map(|id| format!("platform:{id}"))
        .or_else(|| {
            user.filter(|u| !u.open_id.trim().is_empty())
                .map(|u| format!("tiktok:{}", u.open_id))
        })
        // A username can change or be recycled. With no provider ID, only the same token can own these rooms.
        .unwrap_or_else(|| format!("session:{}", pkce::base64url(&pkce::sha256(token.0.as_bytes()))));
    Ok((
        Account {
            username,
            open_id,
            token,
        },
        info,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_ignores_unrelated_and_ambiguous_requests() {
        let request = |method, target, host| format!("{method} {target} HTTP/1.1\r\nHost: {host}");
        let host = "localhost:1234";
        let good = request("GET", "/?success=true&code=x%2By", host);
        assert_eq!(callback(&good, 1234), Some(Ok("x+y".into())));
        assert_eq!(
            callback(&request("GET", "/?success=false&reason=cancel", host), 1234),
            Some(Err(()))
        );
        assert_eq!(
            callback(&request("GET", "/?success=true&code=first&code=second", host), 1234),
            None
        );
        assert_eq!(
            callback(&request("GET", "/favicon.ico?success=true&code=x", host), 1234),
            None
        );
        assert_eq!(callback(&request("POST", "/?success=true&code=x", host), 1234), None);
        assert_eq!(callback(&good, 4321), None);
    }
}
