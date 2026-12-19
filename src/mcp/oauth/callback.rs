//! Loopback OAuth redirect listener (RFC 8252 section 7.3).
//!
//! Binds `127.0.0.1` on an OS-assigned port with path `/callback`. Only one
//! authorization response is accepted. Every request is bounded in size and
//! time, unrelated paths (for example `/favicon.ico`) are answered with 404
//! and do not end the wait, and cancellation/deadline are polled while waiting.

use super::crypto::{constant_time_eq, error_code, header_safe};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

const CALLBACK_PATH: &str = "/callback";
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_QUERY_BYTES: usize = 8192;
const MAX_PARAMS: usize = 64;
const MAX_VALUE_BYTES: usize = 8192;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Bound loopback listener with its exact redirect URI.
pub(crate) struct Pending {
    listener: TcpListener,
    redirect_uri: String,
}

impl Pending {
    pub(crate) fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }
}

/// Bind an IPv4 loopback listener for the redirect URI on `port` (or an
/// OS-assigned ephemeral port when `None`). Rust's standard `TcpListener::bind`
/// sets `SO_REUSEADDR` prior to `bind` on Unix without requiring an active
/// Tokio runtime.
pub(crate) fn bind_port(port: Option<u16>) -> Result<Pending, String> {
    let requested = port.unwrap_or(0);
    let listener =
        TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, requested))).map_err(|_| {
            match port {
                Some(port) => {
                    format!(
                        "could not bind the loopback sign-in callback listener on 127.0.0.1:{port}"
                    )
                }
                None => "could not bind the loopback sign-in callback listener".to_string(),
            }
        })?;
    let bound_port = listener
        .local_addr()
        .map_err(|_| "could not read the loopback callback address".to_string())?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|_| "could not configure the loopback callback listener".to_string())?;
    Ok(Pending {
        listener,
        redirect_uri: format!("http://127.0.0.1:{bound_port}{CALLBACK_PATH}"),
    })
}

/// Bind an ephemeral IPv4 loopback port for the redirect URI.
#[cfg(test)]
pub(crate) fn bind() -> Result<Pending, String> {
    bind_port(None)
}

/// Wait for the authorization response and return the authorization code.
///
/// Polls `manual` (when provided) alongside the loopback listener so operators
/// in headless or SSH sessions can paste the redirected callback URL directly.
///
/// `issuer` is the validated authorization server issuer. RFC 9207 `iss`
/// handling: when the authorization server advertises
/// `authorization_response_iss_parameter_supported`, a missing `iss` is
/// rejected; a present `iss` is always compared byte-exactly.
pub(crate) fn wait(
    pending: Pending,
    state: &str,
    issuer: &str,
    iss_parameter_supported: bool,
    deadline: Instant,
    manual: Option<&Receiver<String>>,
    cancelled: &dyn Fn() -> bool,
) -> Result<String, String> {
    let Pending { listener, .. } = pending;
    loop {
        if cancelled() {
            return Err("login cancelled".into());
        }
        if Instant::now() >= deadline {
            return Err("login timed out".into());
        }
        if let Some(receiver) = manual
            && let Ok(pasted) = receiver.try_recv()
        {
            let trimmed = pasted.trim();
            if !trimmed.is_empty() {
                return validate_manual_url(trimmed, state, issuer, iss_parameter_supported);
            }
        }
        let stream = match listener.accept() {
            Ok((stream, _peer)) => stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(POLL_INTERVAL);
                continue;
            }
            Err(_) => return Err("loopback sign-in callback listener failed".into()),
        };
        match handle(stream, state, issuer, iss_parameter_supported) {
            Handled::Continue => continue,
            Handled::Code(code) => return Ok(code),
            Handled::Failed(message) => return Err(message),
        }
    }
}

fn validate_manual_url(
    raw: &str,
    state: &str,
    issuer: &str,
    iss_parameter_supported: bool,
) -> Result<String, String> {
    let without_fragment = raw.split_once('#').map_or(raw, |(before, _)| before);
    let Some((_, query)) = without_fragment.split_once('?') else {
        return Err("callback omitted the authorization response".into());
    };
    validate_query(query, state, issuer, iss_parameter_supported).map_err(|error| error.message)
}

enum Handled {
    /// Not our callback (wrong path/method, or missing/mismatched state); keep waiting.
    Continue,
    Code(String),
    Failed(String),
}

struct QueryError {
    status: u16,
    html: bool,
    page_text: &'static str,
    message: String,
    stray: bool,
}

impl QueryError {
    fn bad_request(page_text: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 400,
            html: false,
            page_text,
            message: message.into(),
            stray: false,
        }
    }

    fn stray(page_text: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: 400,
            html: false,
            page_text,
            message: message.into(),
            stray: true,
        }
    }
}

fn validate_query(
    query: &str,
    state: &str,
    issuer: &str,
    iss_parameter_supported: bool,
) -> Result<String, QueryError> {
    if query.len() > MAX_QUERY_BYTES {
        return Err(QueryError::bad_request(
            "Sign-in response was too large.",
            "callback response was too large",
        ));
    }
    let params = parse_query(query).map_err(|()| {
        QueryError::bad_request(
            "Sign-in response was malformed.",
            "callback response was malformed",
        )
    })?;
    let mut state_value: Option<&str> = None;
    let mut code: Option<&str> = None;
    let mut issuer_value: Option<&str> = None;
    let mut error: Option<&str> = None;
    for (key, value) in &params {
        let slot = match key.as_str() {
            "state" => &mut state_value,
            "code" => &mut code,
            "iss" => &mut issuer_value,
            "error" => &mut error,
            _ => continue,
        };
        if slot.is_some() {
            return Err(QueryError::bad_request(
                "Sign-in response was ambiguous.",
                "callback repeated a parameter",
            ));
        }
        *slot = Some(value.as_str());
    }
    let Some(returned_state) = state_value else {
        return Err(QueryError::stray(
            "Sign-in response was incomplete.",
            "callback omitted the state parameter",
        ));
    };
    if !constant_time_eq(returned_state.as_bytes(), state.as_bytes()) {
        return Err(QueryError::stray(
            "Sign-in response did not match this request.",
            "callback state mismatch",
        ));
    }
    match (iss_parameter_supported, issuer_value) {
        (true, None) => {
            return Err(QueryError::bad_request(
                "Sign-in response was incomplete.",
                "callback omitted the issuer parameter",
            ));
        }
        (_, Some(returned)) if returned != issuer => {
            return Err(QueryError::bad_request(
                "Sign-in response came from an unexpected issuer.",
                "callback issuer mismatch",
            ));
        }
        _ => {}
    }
    if let Some(error_value) = error {
        return Err(QueryError {
            status: 200,
            html: true,
            page_text: "Authorization was not completed.",
            message: format!("authorization failed: {}", error_code(error_value)),
            stray: false,
        });
    }
    let Some(code_value) = code else {
        return Err(QueryError::bad_request(
            "Sign-in response was incomplete.",
            "callback omitted the authorization code",
        ));
    };
    if !header_safe(code_value, MAX_VALUE_BYTES) {
        return Err(QueryError::bad_request(
            "Sign-in response was malformed.",
            "callback contained an unusable authorization code",
        ));
    }
    Ok(code_value.to_owned())
}

fn handle(
    mut stream: TcpStream,
    state: &str,
    issuer: &str,
    iss_parameter_supported: bool,
) -> Handled {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let Some(request_line) = read_request_line(&mut stream) else {
        respond(&mut stream, 400, "Sign-in request could not be read.");
        return Handled::Continue;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        respond(&mut stream, 405, "Method not allowed.");
        return Handled::Continue;
    }
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    if path != CALLBACK_PATH {
        respond(&mut stream, 404, "Not found.");
        return Handled::Continue;
    }
    let Some(query) = query else {
        respond(&mut stream, 400, "Sign-in response was incomplete.");
        return Handled::Continue;
    };
    match validate_query(query, state, issuer, iss_parameter_supported) {
        Ok(code_value) => {
            respond_page(
                &mut stream,
                200,
                "Callback received. You can close this tab and return to Nexi Agent.",
            );
            Handled::Code(code_value)
        }
        Err(error) => {
            if error.html {
                respond_page(&mut stream, error.status, error.page_text);
            } else {
                respond(&mut stream, error.status, error.page_text);
            }
            if error.stray {
                Handled::Continue
            } else {
                Handled::Failed(error.message)
            }
        }
    }
}

/// Read the HTTP request head and decode only the request line as UTF-8 so
/// unrelated non-UTF-8 headers (such as loopback cookies) are tolerated.
fn read_request_line(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        if buffer.len() >= MAX_REQUEST_BYTES {
            return None;
        }
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let line_end = buffer
        .windows(2)
        .position(|window| window == b"\r\n")
        .unwrap_or(buffer.len());
    std::str::from_utf8(&buffer[..line_end])
        .ok()
        .map(str::to_owned)
}

fn parse_query(query: &str) -> Result<Vec<(String, String)>, ()> {
    let mut params = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        if params.len() >= MAX_PARAMS {
            return Err(());
        }
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        let key = percent_decode(key)?;
        let value = percent_decode(value)?;
        if key.is_empty() || value.len() > MAX_VALUE_BYTES {
            return Err(());
        }
        params.push((key, value));
    }
    Ok(params)
}

/// `application/x-www-form-urlencoded` decoding: `+` is space, `%XX` is a byte.
fn percent_decode(text: &str) -> Result<String, ()> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err(());
                }
                let high = hex(bytes[index + 1]).ok_or(())?;
                let low = hex(bytes[index + 2]).ok_or(())?;
                out.push((high << 4) | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn respond(stream: &mut TcpStream, status: u16, text: &str) {
    let body = format!("{text}\n");
    write_response(stream, status, "text/plain; charset=utf-8", &body);
}

/// Static HTML page for the browser; never reflects query text.
fn respond_page(stream: &mut TcpStream, status: u16, text: &str) {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Nexi sign-in</title></head><body><p>{text}</p></body></html>\n"
    );
    write_response(stream, status, "text/html; charset=utf-8", &body);
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_decoding() {
        let params = parse_query("code=a%2Fb%2Bc&state=x+y&empty=&flag").unwrap();
        assert_eq!(
            params,
            vec![
                ("code".into(), "a/b+c".into()),
                ("state".into(), "x y".into()),
                ("empty".into(), String::new()),
                ("flag".into(), String::new()),
            ]
        );
        assert!(parse_query("code=%").is_err());
        assert!(parse_query("code=%zz").is_err());
        assert!(parse_query("code=%ff").is_err());
        assert!(parse_query(&"a=b&".repeat(MAX_PARAMS + 1)).is_err());
    }

    #[test]
    fn redirect_uri_is_loopback_with_fixed_path() {
        let pending = bind().unwrap();
        let uri = pending.redirect_uri();
        assert!(uri.starts_with("http://127.0.0.1:"));
        assert!(uri.ends_with("/callback"));
        let port: u16 = uri
            .trim_start_matches("http://127.0.0.1:")
            .trim_end_matches("/callback")
            .parse()
            .unwrap();
        assert_ne!(port, 0);
    }
}
