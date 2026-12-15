// HTTP 보안 경계 가드: Host/Origin 검증, 대시보드 인증 미들웨어, 바인드 안전성 검증을 담당한다.

use super::*;

/// 대시보드 로그인 쿠키 이름. EventSource는 Authorization 헤더를 붙일 수 없어, 브라우저 경로는
/// 토큰을 한 번 제출해 HttpOnly 쿠키로 받는 방식을 쓴다(JS가 토큰을 읽을 수 없고 SSE에도 자동
/// 동봉된다). 비브라우저 클라이언트(watch-results 등)는 기존 Bearer 헤더를 그대로 쓴다.
#[cfg(feature = "serve")]
pub(super) const DASHBOARD_COOKIE: &str = "tuna_dashboard_token";

/// 대시보드 쓰기/로그인이 요구하는 커스텀 헤더 이름. cross-site 단순 요청(form·fetch no-cors)은
/// 커스텀 헤더를 붙일 수 없어, 토큰이 없는 loopback 구성에서도 CSRF 제출을 막는 1차 방어다.
#[cfg(feature = "serve")]
pub(super) const DASHBOARD_HEADER: &str = "x-tuna-dashboard";

/// Host 헤더 값에서 호스트 부분만 뽑아 소문자로 정규화한다. 포트·IPv6 대괄호·말미 점을 제거한다.
/// 형식이 애매하면 None(호출부가 거부한다).
#[cfg(feature = "serve")]
fn host_part(host_header: &str) -> Option<String> {
    let h = host_header.trim();
    if h.is_empty() || h.contains(char::is_whitespace) || h.contains('/') {
        return None;
    }
    let host = if let Some(rest) = h.strip_prefix('[') {
        // "[::1]" 또는 "[::1]:8770" 형태만 허용한다.
        let (inside, tail) = rest.split_once(']')?;
        if !tail.is_empty() && !tail.starts_with(':') {
            return None;
        }
        inside
    } else if let Some((name, _port)) = h.rsplit_once(':') {
        // 콜론이 둘 이상이면 대괄호 없는 IPv6 표기라 Host로는 부적합하다.
        if name.contains(':') {
            return None;
        }
        name
    } else {
        h
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() { None } else { Some(host) }
}

/// Host가 허용 목록에 드는지 판정한다(DNS 리바인딩 방어의 핵심).
///
/// 허용: `localhost`·`*.localhost` 이름과 IP 리터럴 전부. IP 리터럴은 공격자 도메인이 브라우저
/// origin으로 위장할 수 없어 리바인딩 표면이 아니고, LAN IP로 접속하는 기존 MCP/대시보드 클라이언트를
/// 깨지 않는다. 그 외 DNS 이름(공격자 도메인이 loopback/LAN IP로 해석되는 리바인딩 포함)은 거부한다.
/// 대가로 `http://win-pc:8770` 같은 호스트명 접속은 막히며, IP나 localhost로 접속해야 한다.
#[cfg(feature = "serve")]
pub(super) fn host_allowed(host_header: &str) -> bool {
    let Some(host) = host_part(host_header) else {
        return false;
    };
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    // zone id(%25eth0 등) 포함 표기는 파싱 대상에서 제외한다(거부 쪽이 안전하다).
    if host.contains('%') {
        return false;
    }
    host.parse::<std::net::IpAddr>().is_ok()
}

/// 요청의 Host/Origin이 보안 경계 안에 드는지 판정한다(순수 함수).
/// - Host 헤더 필수 + 허용 목록(host_allowed) 통과.
/// - Origin이 있으면 같은 authority(Host 헤더와 동일)여야 한다. 브라우저 cross-site 요청과
///   리바인딩 사이트의 요청을 여기서 거른다. Origin 없는 비브라우저 클라이언트(curl·훅·MCP)는 통과.
#[cfg(feature = "serve")]
pub(super) fn host_origin_allowed(headers: &axum::http::HeaderMap) -> bool {
    let Some(host) = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    if !host_allowed(host) {
        return false;
    }
    if let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        let Some(authority) = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
        else {
            return false;
        };
        // Origin authority는 경로 없이 host[:port]만 온다. Host 헤더와 정확히 같아야 same-origin이다.
        if authority.contains('/') || !authority.eq_ignore_ascii_case(host.trim()) {
            return false;
        }
    }
    true
}

/// 쿠키 값용 percent-encoding(unreserved만 통과). 토큰에 `;`·공백 등이 있어도 쿠키가 깨지지 않는다.
#[cfg(feature = "serve")]
fn cookie_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// cookie_encode의 역변환. 형식이 깨졌으면 None.
#[cfg(feature = "serve")]
fn cookie_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = value.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Authorization Bearer 또는 대시보드 로그인 쿠키가 기대 토큰과 일치하는지 판정한다(상수시간 비교).
/// 토큰 미설정(None)이면 인증 게이트 자체가 없어 true다(loopback 전용 바인드가 전제이며,
/// 비-loopback 무토큰은 validate_serve_security가 기동을 거부한다).
#[cfg(feature = "serve")]
pub(super) fn dashboard_authorized(
    headers: &axum::http::HeaderMap,
    expected_token: &Option<String>,
) -> bool {
    let Some(tok) = expected_token else {
        return true;
    };
    if let Some(auth) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && constant_time_eq(auth.as_bytes(), format!("Bearer {tok}").as_bytes())
    {
        return true;
    }
    let Some(cookie) = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    cookie.split(';').any(|pair| {
        pair.trim()
            .strip_prefix(DASHBOARD_COOKIE)
            .and_then(|rest| rest.strip_prefix('='))
            .and_then(cookie_decode)
            .is_some_and(|v| constant_time_eq(v.as_bytes(), tok.as_bytes()))
    })
}

/// 커스텀 대시보드 헤더가 붙었는지 판정한다(goal·login의 CSRF 방어).
#[cfg(feature = "serve")]
pub(super) fn has_dashboard_header(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key(DASHBOARD_HEADER)
}

/// POST /dashboard/login: 브라우저가 토큰을 한 번 제출하면 HttpOnly 쿠키를 발급한다.
/// SPA 정적 자산은 무인증으로 열려 있어 이 엔드포인트로 로그인한 뒤 데이터 라우트와 SSE가 열린다.
/// Secure 속성은 붙이지 않는다: 평문 HTTP LAN 접속에서 쿠키가 버려져 로그인이 무효가 되기 때문이다
/// (평문 HTTP 전제 자체는 기동 경고로 명시한다).
#[cfg(feature = "serve")]
pub(super) async fn dashboard_login_handler(
    axum::Extension(dash_token): axum::Extension<Arc<Option<String>>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(expected) = dash_token.as_ref() else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            "이 코어는 토큰이 설정되지 않아 로그인이 필요 없습니다.",
        )
            .into_response();
    };
    if !has_dashboard_header(&headers) || is_cross_site(&headers) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            "cross-site 요청 거부(local CSRF 방어).",
        )
            .into_response();
    }
    #[derive(serde::Deserialize)]
    struct LoginReq {
        token: String,
    }
    let req: LoginReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                format!("잘못된 요청: {e}"),
            )
                .into_response();
        }
    };
    if !constant_time_eq(req.token.as_bytes(), expected.as_bytes()) {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            "토큰이 일치하지 않습니다.",
        )
            .into_response();
    }
    let cookie = format!(
        "{DASHBOARD_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/dashboard; Max-Age=2592000",
        cookie_encode(expected)
    );
    (
        axum::http::StatusCode::OK,
        [(axum::http::header::SET_COOKIE, cookie)],
        "ok",
    )
        .into_response()
}

/// 바인드 주소 문자열이 loopback 전용인지 판정한다. localhost 이름과 loopback IP만 true이고,
/// 와일드카드(0.0.0.0·::)와 그 외 호스트명은 전부 false다(확정할 수 없으면 노출 쪽으로 본다).
#[cfg(feature = "serve")]
pub(super) fn is_loopback_bind(addr: &str) -> bool {
    let Some(host) = host_part(addr) else {
        return false;
    };
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.to_canonical().is_loopback())
        .unwrap_or(false)
}

/// 서버 기동 전 보안 검증. 토큰이 있으면 빈 값·placeholder를 거부하고, 비-loopback 바인드에
/// 토큰이 없으면 기동 자체를 거부한다(무인증 /mcp·/a2a는 사실상 원격 코드 실행이라 경고로
/// 끝낼 수 없다). serve/core/node 진입점이 모두 이 검증을 거친다.
#[cfg(feature = "serve")]
pub fn validate_serve_security(addr: &str, token: Option<&str>) -> Result<(), String> {
    if let Some(tok) = token {
        crate::config::validate_token_value(tok)
            .map_err(|e| format!("브로커 토큰이 유효하지 않습니다: {e}"))?;
    }
    if token.is_none() && !is_loopback_bind(addr) {
        return Err(format!(
            "비-loopback({addr}) 바인드에는 토큰이 필수입니다. 무인증 /mcp·/a2a·대시보드가 원격에 \
             그대로 노출되므로 기동을 거부합니다. TUNA_BROKER_TOKEN 또는 --token으로 토큰을 \
             설정하거나, 로컬 전용이면 127.0.0.1 바인드를 쓰세요."
        ));
    }
    Ok(())
}
