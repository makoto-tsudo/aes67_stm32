//! 設定用のWeb画面（HTTP/1.1、1リクエストごとに切断）。

use core::fmt::{self, Write};

use heapless::{String, Vec};

use crate::settings::{self, FIELDS, PASSWORD, Settings};
use crate::status::Status;

/// リクエスト全体（ヘッダーと本文）の最大長
pub const MAX_REQUEST: usize = 4096;
/// 応答の最大長
pub const MAX_RESPONSE: usize = 12 * 1024;

const USER: &str = "admin";

#[derive(Debug, PartialEq, Eq)]
pub struct Request<'a> {
    method: &'a str,
    path: &'a str,
    headers: &'a str,
    body: &'a str,
}

/// 処理できないリクエスト
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestError {
    Malformed,
    TooLarge,
}

impl<'a> Request<'a> {
    /// 受信済みのデータを解釈する。まだ途中なら `None`。
    pub fn parse(data: &'a [u8]) -> Result<Option<Self>, RequestError> {
        let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
            return if data.len() < MAX_REQUEST { Ok(None) } else { Err(RequestError::TooLarge) };
        };
        let malformed = |_| RequestError::Malformed;
        let head = core::str::from_utf8(&data[..end]).map_err(malformed)?;
        let (first, headers) = head.split_once("\r\n").unwrap_or((head, ""));
        let mut words = first.split(' ');
        let (Some(method), Some(path)) = (words.next(), words.next()) else {
            return Err(RequestError::Malformed);
        };
        let mut request = Self { method, path, headers, body: "" };
        let length = match request.header("Content-Length") {
            Some(length) => length.parse::<usize>().map_err(|_| RequestError::Malformed)?,
            None => 0,
        };
        let start = end + 4;
        if length > MAX_REQUEST - start {
            return Err(RequestError::TooLarge);
        }
        let Some(body) = data.get(start..start + length) else { return Ok(None) };
        request.body = core::str::from_utf8(body).map_err(malformed)?;
        Ok(Some(request))
    }

    fn header(&self, name: &str) -> Option<&'a str> {
        let mut lines = self.headers.split("\r\n").filter_map(|l| l.split_once(':'));
        lines.find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, value)| value.trim())
    }

    fn is_authorized(&self, password: &str) -> bool {
        let given = self.header("Authorization").and_then(|v| v.split_once(' '));
        let Some((_, given)) = given.filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Basic")) else {
            return false;
        };
        let expected = credentials(password);
        // 一致した長さが応答時間に現れないよう、最後まで比べる。
        let differs = given.bytes().zip(expected.bytes()).fold(0, |d, (a, b)| d | (a ^ b));
        !password.is_empty() && given.len() == expected.len() && differs == 0
    }

    /// 他のサイトのページから送られたものでないか。ブラウザは認証情報を自動で付けてしまう。
    fn is_same_origin(&self) -> bool {
        self.header("Origin").is_none_or(|o| o.strip_prefix("http://") == self.header("Host"))
    }
}

/// `admin:<パスワード>` のBase64
fn credentials(password: &str) -> String<64> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut plain = Vec::<u8, 48>::new();
    for part in [USER, ":", password] {
        let _ = plain.extend_from_slice(part.as_bytes());
    }
    let mut out = String::new();
    for chunk in plain.chunks(3) {
        let byte = |i: usize| chunk.get(i).copied().unwrap_or(0) as u32;
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            let c = if i <= chunk.len() { TABLE[(bits >> (18 - 6 * i) & 63) as usize] } else { b'=' };
            let _ = out.push(c as char);
        }
    }
    out
}

type Errors = Vec<(&'static str, &'static str), { FIELDS.len() }>;

#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)] // ヒープがないため、設定をそのまま持つ
pub enum Reply {
    BadRequest,
    TooLarge,
    Unauthorized,
    Forbidden,
    NotFound,
    /// 入力画面。使えなかった値があれば、項目名と理由を示す。
    Form(Settings, Errors),
    /// 状態を集めて `Status` を返す。
    ShowStatus,
    Status(Status),
    /// レベルメーターの画面
    Meter,
    /// 続けて、接続が切れるまで `level::Event` を送る。使用中なら代わりに `Busy` を返す。
    Levels,
    Busy,
    /// 保存して、結果に応じて `Saved` か `SaveFailed` を返す。
    Save(Settings),
    Saved(Settings),
    SaveFailed,
}

impl From<RequestError> for Reply {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Malformed => Self::BadRequest,
            RequestError::TooLarge => Self::TooLarge,
        }
    }
}

pub fn handle(request: &Request<'_>, current: &Settings) -> Reply {
    if !request.is_authorized(&current.password) {
        return Reply::Unauthorized;
    }
    match (request.method, request.path) {
        ("GET", "/") => Reply::Form(current.clone(), Vec::new()),
        ("GET", "/status") => Reply::ShowStatus,
        ("GET", "/meter") => Reply::Meter,
        ("GET", "/levels") if !request.is_same_origin() => Reply::Forbidden,
        ("GET", "/levels") => Reply::Levels,
        ("POST", "/") if !request.is_same_origin() => Reply::Forbidden,
        ("POST", "/") => submit(request.body, current),
        _ => Reply::NotFound,
    }
}

fn submit(body: &str, current: &Settings) -> Reply {
    let mut settings = current.clone();
    let mut errors = Errors::new();
    for (key, value) in body.split('&').filter_map(|pair| pair.split_once('=')) {
        let Some(field) = FIELDS.iter().find(|f| f.key == key) else { continue };
        // 今のパスワードは画面に出さないので、空欄は「変更なし」とみなす。
        if key == PASSWORD && value.is_empty() {
            continue;
        }
        let decoded = decode(value).ok_or("長すぎるか、使えない文字が含まれています");
        if let Err(e) = decoded.and_then(|v| settings.set(key, &v)) {
            let _ = errors.push((field.label, e));
        }
    }
    if errors.is_empty()
        && let Err((key, e)) = settings.check_combination()
    {
        let label = FIELDS.iter().find(|f| f.key == key).map_or(key, |f| f.label);
        let _ = errors.push((label, e));
    }
    if !errors.is_empty() && settings.password != current.password {
        // 画面に戻せないので、もう一度入力してもらう。
        let _ = errors.push(("Web画面のパスワード", "変更する場合は、もう一度入力してください"));
    }
    if errors.is_empty() { Reply::Save(settings) } else { Reply::Form(settings, errors) }
}

/// `application/x-www-form-urlencoded` の値を元に戻す。
fn decode(value: &str) -> Option<String<256>> {
    let mut out = Vec::new();
    let mut bytes = value.bytes();
    while let Some(byte) = bytes.next() {
        let byte = match byte {
            b'+' => b' ',
            b'%' => {
                let mut digit = || (bytes.next()? as char).to_digit(16);
                (digit()? << 4 | digit()?) as u8
            }
            other => other,
        };
        out.push(byte).ok()?;
    }
    String::from_utf8(out).ok()
}

impl Reply {
    pub fn write(&self, out: &mut impl Write) -> fmt::Result {
        if *self == Self::Levels {
            return out.write_str(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\n\
                 Connection: close\r\n\r\n",
            );
        }
        let status = match self {
            Self::BadRequest => "400 Bad Request",
            Self::Unauthorized => "401 Unauthorized",
            Self::Forbidden => "403 Forbidden",
            Self::NotFound => "404 Not Found",
            Self::TooLarge => "413 Content Too Large",
            Self::SaveFailed => "500 Internal Server Error",
            Self::Busy => "503 Service Unavailable",
            Self::Form(..)
            | Self::ShowStatus
            | Self::Status(_)
            | Self::Meter
            | Self::Levels
            | Self::Save(_)
            | Self::Saved(_) => "200 OK",
        };
        write!(out, "HTTP/1.1 {status}\r\n")?;
        if *self == Self::Unauthorized {
            out.write_str("WWW-Authenticate: Basic realm=\"AES67 bridge\", charset=\"UTF-8\"\r\n")?;
        }
        out.write_str(
            "Content-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\n\
             X-Frame-Options: DENY\r\nConnection: close\r\n\r\n\
             <!DOCTYPE html><html lang=\"ja\"><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width\"><title>AES67 bridge</title><style>\
             body{font:16px/1.5 sans-serif;max-width:40rem;margin:2rem auto;padding:0 1rem}\
             label{display:block;margin:1rem 0}input,select{display:block;box-sizing:border-box;width:100%;\
             font:inherit;padding:.4rem}small{color:#555}button{font:inherit;padding:.5rem 1.5rem}\
             .e{color:#b00020}.o{color:#00692b}h2{font-size:1.1rem;margin:1.5rem 0 .3rem}\
             table{width:100%;border-collapse:collapse}th,td{padding:.2rem 0;border-bottom:1px solid #ddd;\
             text-align:left;font-weight:normal}th{width:50%;color:#555}</style>",
        )?;
        if matches!(self, Self::Status(_)) {
            out.write_str("<meta http-equiv=\"refresh\" content=\"2\">")?;
        }
        out.write_str("<h1>AES67 bridge</h1>")?;
        if matches!(self, Self::Status(_) | Self::Meter | Self::Form(..)) {
            out.write_str(
                "<p><a href=\"/\">設定</a> | <a href=\"/status\">状態</a> | \
                 <a href=\"/meter\">メーター</a></p>",
            )?;
        }
        match self {
            Self::Form(settings, errors) => write_form(out, settings, errors),
            Self::Status(status) => status.write(out),
            Self::Meter => out.write_str(include_str!("meter.html")),
            Self::ShowStatus | Self::Save(_) => Ok(()),
            Self::Saved(settings) => {
                out.write_str("<p>保存しました。再起動しています。</p><p>数秒後に ")?;
                match settings.ip {
                    Some((ip, _)) => {
                        write!(out, "<a href=\"http://{ip}/\">http://{ip}/</a> を開いてください。</p>")
                    }
                    None => out.write_str(
                        "<a href=\"/\">設定画面</a> を開いてください。\
                         DHCPではアドレスが変わることがあります。</p>",
                    ),
                }
            }
            Self::SaveFailed => {
                out.write_str("<p class=\"e\">保存できませんでした。前の設定のまま動いています。</p>")
            }
            Self::Unauthorized => write!(out, "<p>ユーザー名 {USER} とパスワードが必要です。</p>"),
            _ => write!(out, "<p>{status}</p>"),
        }
    }
}

fn write_form(out: &mut impl Write, settings: &Settings, errors: &Errors) -> fmt::Result {
    for (label, error) in errors {
        write!(out, "<p class=\"e\">{label}: {error}</p>")?;
    }
    if !errors.is_empty() {
        out.write_str("<p class=\"e\">まだ保存していません。</p>")?;
    }
    out.write_str("<form method=\"post\" action=\"/\">")?;
    for field in &FIELDS {
        let key = field.key;
        write!(out, "<label>{}", field.label)?;
        let options = settings::options(key);
        if !options.is_empty() {
            let mut value = String::<8>::new();
            settings.write_value(key, &mut value)?;
            write!(out, "<select name=\"{key}\">")?;
            for name in options {
                let selected = if value == *name { " selected" } else { "" };
                write!(out, "<option{selected}>{name}</option>")?;
            }
            write!(out, "</select><small>{}</small></label>", field.hint)?;
        } else if key == PASSWORD {
            write!(
                out,
                "<input type=\"password\" name=\"{key}\" autocomplete=\"new-password\">\
                 <small>変更するときだけ入力（半角8〜32文字）</small></label>"
            )?;
        } else {
            write!(out, "<input name=\"{key}\" value=\"")?;
            settings.write_value(key, &mut Escape(out))?;
            write!(out, "\"><small>{}</small></label>", field.hint)?;
        }
    }
    out.write_str("<button>保存して再起動</button> 再起動中は音声が数秒止まります。</form>")
}

/// HTMLの属性値として安全な形で書く。
pub(crate) struct Escape<'a, W>(pub &'a mut W);

impl<W: Write> Write for Escape<'_, W> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            match c {
                '&' => self.0.write_str("&amp;")?,
                '<' => self.0.write_str("&lt;")?,
                '>' => self.0.write_str("&gt;")?,
                '"' => self.0.write_str("&quot;")?,
                _ => self.0.write_char(c)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::format;

    use super::*;
    use crate::settings::tests::{defaults, longest};

    // "admin:secret-pass"
    const AUTH: &str = "Authorization: Basic YWRtaW46c2VjcmV0LXBhc3M=\r\n";

    fn current() -> Settings {
        let mut s = defaults();
        s.set("password", "secret-pass").unwrap();
        s
    }

    fn request(method: &str, headers: &str, body: &str) -> std::string::String {
        format!(
            "{method} / HTTP/1.1\r\nHost: 10.0.0.1\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn reply(text: &str, settings: &Settings) -> Reply {
        handle(&Request::parse(text.as_bytes()).unwrap().unwrap(), settings)
    }

    #[test]
    fn requires_the_password() {
        assert!(matches!(reply(&request("GET", AUTH, ""), &current()), Reply::Form(..)));
        assert_eq!(reply(&request("GET", "", ""), &current()), Reply::Unauthorized);
        let wrong = AUTH.replace("YWR", "YWQ");
        assert_eq!(reply(&request("POST", &wrong, "latency=200"), &current()), Reply::Unauthorized);
        // パスワード未設定なら、空のパスワードでも入れない ("admin:")
        let empty = "Authorization: Basic YWRtaW46\r\n";
        assert_eq!(reply(&request("GET", empty, ""), &defaults()), Reply::Unauthorized);
    }

    #[test]
    fn rejects_posts_from_other_sites() {
        let from = |origin: &str| request("POST", &format!("{AUTH}Origin: {origin}\r\n"), "latency=200");
        assert_eq!(reply(&from("http://evil.example"), &current()), Reply::Forbidden);
        assert_eq!(reply(&from("null"), &current()), Reply::Forbidden);
        assert!(matches!(reply(&from("http://10.0.0.1"), &current()), Reply::Save(_)));
    }

    #[test]
    fn saves_submitted_values() {
        let body = "ip=192.168.1.10%2F24&tx_session=%E4%BC%9A%E8%AD%B0+A&password=&unknown=1";
        let Reply::Save(s) = reply(&request("POST", AUTH, body), &current()) else { panic!() };
        assert_eq!(s.ip.unwrap().1, 24);
        assert_eq!(s.tx_session, "会議 A");
        assert_eq!(s.password, "secret-pass");
    }

    #[test]
    fn invalid_values_are_reported_and_not_saved() {
        let body = "latency=1&ptp_domain=5&tx_session=%ZZ";
        let Reply::Form(s, errors) = reply(&request("POST", AUTH, body), &current()) else { panic!() };
        assert_eq!((s.latency, s.ptp_domain, errors.len()), (144, 5, 2));

        let body = "password=new-password&latency=1";
        let Reply::Form(_, errors) = reply(&request("POST", AUTH, body), &current()) else { panic!() };
        assert!(errors.iter().any(|(label, _)| label.contains("パスワード")));
    }

    #[test]
    fn gateway_outside_the_subnet_is_reported() {
        let body = "ip=192.168.1.10%2F24&gateway=192.168.2.1";
        let Reply::Form(_, errors) = reply(&request("POST", AUTH, body), &current()) else { panic!() };
        assert_eq!(errors[0].0, "ゲートウェイ");
    }

    #[test]
    fn status_page_requires_the_password_and_fits() {
        let page = |auth| request("GET", auth, "").replace("GET /", "GET /status");
        assert_eq!(reply(&page(""), &current()), Reply::Unauthorized);
        assert_eq!(reply(&page(AUTH), &current()), Reply::ShowStatus);
        let mut out = String::<MAX_RESPONSE>::new();
        let boot = crate::fault::tests::longest();
        let status = Status { boot, ..crate::status::tests::running() };
        Reply::Status(status).write(&mut out).unwrap();
        assert!(out.contains("http-equiv=\"refresh\""));
    }

    #[test]
    fn meter_requires_the_password_and_fits() {
        let get = |path: &str, headers: &str| {
            reply(&request("GET", headers, "").replace("GET /", &format!("GET {path}")), &current())
        };
        for (path, expected) in [("/meter", Reply::Meter), ("/levels", Reply::Levels)] {
            assert_eq!(get(path, ""), Reply::Unauthorized);
            assert_eq!(get(path, AUTH), expected);
        }
        assert_eq!(get("/levels", &format!("{AUTH}Origin: http://evil.example\r\n")), Reply::Forbidden);

        let mut out = String::<MAX_RESPONSE>::new();
        Reply::Meter.write(&mut out).unwrap();
        assert!(out.trim_end().ends_with("</script>"));
        out.clear();
        Reply::Levels.write(&mut out).unwrap();
        assert!(out.contains("text/event-stream") && out.ends_with("\r\n\r\n"));
        out.clear();
        Reply::Busy.write(&mut out).unwrap();
        assert!(out.starts_with("HTTP/1.1 503 "));
    }

    #[test]
    fn waits_for_the_whole_request() {
        let text = request("POST", AUTH, "latency=200");
        for len in 0..text.len() {
            assert_eq!(Request::parse(&text.as_bytes()[..len]), Ok(None));
        }
        let parse = |t: &str| Request::parse(t.as_bytes()).map(|_| ());
        assert_eq!(parse("POST / HTTP/1.1\r\nContent-Length: 99999\r\n\r\n"), Err(RequestError::TooLarge));
        assert_eq!(parse("POST / HTTP/1.1\r\nContent-Length: -1\r\n\r\n"), Err(RequestError::Malformed));
        assert_eq!(parse(&"a".repeat(MAX_REQUEST)), Err(RequestError::TooLarge));
        assert_eq!(parse("\r\n\r\n"), Err(RequestError::Malformed));
    }

    #[test]
    fn page_fits_escapes_values_and_hides_the_password() {
        let mut errors = Errors::new();
        for field in &FIELDS {
            errors.push((field.label, "長すぎるか、使えない文字が含まれています")).unwrap();
        }
        let mut s = longest();
        let mut out = String::<MAX_RESPONSE>::new();
        Reply::Form(s.clone(), errors).write(&mut out).unwrap();
        assert!(!out.contains("pppp"));

        s.set("tx_session", "\"><script>").unwrap();
        out.clear();
        Reply::Form(s, Errors::new()).write(&mut out).unwrap();
        assert!(out.contains("&quot;&gt;&lt;script&gt;") && !out.contains("<script>"));
    }
}
