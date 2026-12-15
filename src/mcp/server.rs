// HTTP 전송 계층과 총감독 대시보드: axum 서버·SSE·라우트·정적 자산 서빙을 담당한다.

use super::*;

/// HTTP MCP 서버를 기동한다. serve 피처 전용.
#[cfg(feature = "serve")]
pub async fn start_http_mcp_server(
    addr: &str,
    retriever: Arc<dyn ContextRetriever>,
    reader: Option<Arc<dyn TranscriptReader>>,
    writer: Option<Arc<dyn TranscriptWriter>>,
    roster: Option<Vec<RosterSeat>>,
    token: Option<String>,
    a2a_store: Arc<std::sync::Mutex<crate::store::sqlite::SqliteStore>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    validate_serve_security(addr, token.as_deref())?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    serve_http_mcp_on_listener(
        listener, retriever, reader, writer, roster, token, a2a_store,
    )
    .await
}

/// 이미 바인드된 TcpListener로 HTTP MCP 서버를 서빙한다(테스트에서도 재사용).
/// 같은 axum app에 MCP(`/mcp`)와 A2A(`/a2a`, `/.well-known/agent-card.json`)를 함께 마운트한다
/// (docs/design/v2-a2a-partner-delegation_2026-07-02.md §4: "코어 = A2A 서버 + 기존 axum HTTP 재사용").
#[cfg(feature = "serve")]
pub async fn serve_http_mcp_on_listener(
    listener: tokio::net::TcpListener,
    retriever: Arc<dyn ContextRetriever>,
    reader: Option<Arc<dyn TranscriptReader>>,
    writer: Option<Arc<dyn TranscriptWriter>>,
    roster: Option<Vec<RosterSeat>>,
    token: Option<String>,
    a2a_store: Arc<std::sync::Mutex<crate::store::sqlite::SqliteStore>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use axum::{
        Router,
        extract::Request,
        http::{StatusCode, header::AUTHORIZATION},
        middleware::{self, Next},
        response::IntoResponse,
        routing::get,
    };
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    };

    // A2A Agent Card는 bind 주소에서 파생되는 정적 값이라 router 조립 전에 먼저 만든다.
    let bound_addr = listener.local_addr()?;
    // 비-loopback 무토큰은 하드 거부한다(무인증 원격 노출은 경고로 끝낼 수 없다). 토큰이 있어도
    // 평문 HTTP + 단일 공유 토큰이라 신뢰할 수 있는 LAN 전제를 기동 로그에 명시한다.
    validate_serve_security(&bound_addr.to_string(), token.as_deref())?;
    if !bound_addr.ip().to_canonical().is_loopback() {
        eprintln!(
            "[serve] 경고: 비-loopback({bound_addr}) 바인드입니다. 인증은 평문 HTTP 위 단일 공유              토큰뿐이라, 신뢰할 수 있는 LAN에서만 운용하세요."
        );
    }
    let a2a_url = core_a2a_url(&bound_addr.to_string());
    let agent_card = crate::a2a_server::build_agent_card(&a2a_url);
    // MCP inbox 툴(poll_tasks/claim_task/complete_task)도 같은 a2a_store Arc를 공유한다(새 커넥션을
    // 만들지 않고 단일 mutex로 직렬화. Phase 1 저볼륨 전제. docs/design/v2-a2a-partner-delegation_2026-07-02.md §10-1).
    let a2a_store_for_mcp = a2a_store.clone();
    // 대시보드 SSE/roster용 clone(같은 store = 같은 이벤트버스·로스터를 공유한다).
    let a2a_store_for_dash = a2a_store.clone();
    // v2-47 #3: 브로커 기동 시각을 config에 기록한다(헬스 패널 uptime 소스). 매 기동 덮어씀(프로세스별
    // uptime). serve/core/node 세 진입점이 이 함수로 수렴하므로 여기 한 곳이면 전부 커버한다. axum::serve
    // 진입(아래) 이전 동기 기록이라 첫 헬스 요청 전에 항상 존재. best-effort(실패는 로그만, 기동 막지 않음).
    {
        let store = a2a_store.lock().unwrap_or_else(|e| e.into_inner());
        match store
            .now()
            .and_then(|n| store.set_config("broker_started_at", &n))
        {
            Ok(()) => {}
            Err(e) => eprintln!("[serve] 브로커 기동 시각 기록 실패(무시): {e}"),
        }
        // v2-56 기동 고아 sweep: 재기동으로 driver(인메모리)가 소멸한 토론의 열린 task를 failed로
        // 전이한다(사유=broker restart, failed terminal이 곧 watch-results 통지). 서빙 개시 전 동기
        // 실행이라 재기동 직후 시작된 새 토론의 task를 고아로 오인할 창이 없고, 방금 실패 처리된
        // task는 아래 백그라운드 backfill이 이번 기동에 색인한다.
        match store.fail_orphan_debate_tasks() {
            Ok(n) if n > 0 => eprintln!("[debate-sweep] 재기동 고아 토론 task {n}건 실패 처리"),
            Ok(_) => {}
            Err(e) => eprintln!("[debate-sweep] 고아 sweep 실패(무시): {e}"),
        }
    }
    // v2-45 P6a/P6b: 기동 housekeeping을 하나의 백그라운드 태스크로 던진다(서버 기동을 막지 않음,
    // gemini 리뷰). ① 미색인 종결 task를 mesh 기억에 백필(구 바이너리 완료분·유실 보완) → ② 그 뒤
    // 색인된 오래된 종결을 슬림화(history·completed 요청 비움, artifacts·실패사유 보존) + WAL 체크포인트.
    // 한 태스크로 묶어 백필→prune 순서를 지킨다(방금 색인된 오래된 task도 이번에 슬림화). a2a_store는
    // mutex라 라이브 핸들러와 직렬화되어 동시 실행 안전. best-effort(실패는 다음 기동 재시도).
    {
        let a2a = a2a_store.clone();
        let w = writer.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(w) = &w {
                crate::mcp::backfill_unindexed_terminal_tasks(&a2a, w);
            }
            let store = a2a.lock().unwrap_or_else(|e| e.into_inner());
            match store.prune_terminal_tasks(TERMINAL_RETAIN_DAYS) {
                Ok(n) if n > 0 => eprintln!("[retention] 오래된 종결 task {n}건 슬림화"),
                Ok(_) => {}
                Err(e) => eprintln!("[retention] 슬림화 실패(무시): {e}"),
            }
            if let Err(e) = store.wal_checkpoint() {
                eprintln!("[retention] WAL 체크포인트 실패(무시): {e}");
            }
        });
    }
    // lease 만료 주기 sweep: poll/list 호출이 없어도 죽은 워커의 task가 회수·격리되게 한다
    // (기존에는 poll 의존이라 아무도 조회하지 않으면 만료 task가 무기한 working으로 남았다).
    // 주기 60초는 워커 heartbeat 틱과 같고 lease(30분)보다 훨씬 촘촘하다. 전이 이벤트는
    // expire_stale_claims가 emit하므로 SSE 구독자도 즉시 본다.
    {
        let a2a = a2a_store.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let a2a2 = a2a.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    let store = a2a2.lock().unwrap_or_else(|e| e.into_inner());
                    store.expire_stale_claims()
                })
                .await;
                match outcome {
                    Ok(Ok(n)) if n > 0 => {
                        eprintln!("[lease-sweep] 만료 lease {n}건 회수/격리");
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => eprintln!("[lease-sweep] sweep 실패(무시): {e}"),
                    Err(e) => eprintln!("[lease-sweep] sweep 태스크 실패(무시): {e}"),
                }
            }
        });
    }
    let a2a_router = crate::a2a_server::build_router(a2a_store, agent_card);

    let retriever2 = retriever.clone();
    // /dashboard/search 서브라우터 state용(MCP search_context와 같은 retriever = 형태소+FTS 재사용).
    let retriever_for_search = retriever.clone();
    let reader2 = reader.clone();
    let writer2 = writer.clone();
    let roster2 = roster.clone();
    // v2-56 mesh 토론 레지스트리: 브로커 프로세스당 1개(동시 1건 제한의 단일 소스). 요청마다 새로
    // 만드는 TunaSearchServer 인스턴스들이 같은 Arc를 공유해야 start/stop이 서로 보인다.
    let discussions = Arc::new(crate::discussion::DiscussionRegistry::new());
    // service_factory: 요청마다 새 TunaSearchServer 인스턴스를 생성한다(Clone 불필요, Arc 공유).
    let service: StreamableHttpService<TunaSearchServer, LocalSessionManager> =
        StreamableHttpService::new(
            move || {
                let mut s = TunaSearchServer::new(retriever2.clone())
                    .with_a2a_store(a2a_store_for_mcp.clone())
                    .with_discussions(discussions.clone());
                if let Some(r) = &reader2 {
                    s = s.with_transcript_reader(r.clone());
                }
                if let Some(w) = &writer2 {
                    s = s.with_transcript_writer(w.clone());
                }
                if let Some(rs) = &roster2 {
                    s = s.with_roster(rs.clone());
                }
                Ok(s)
            },
            Default::default(), // Arc::new(LocalSessionManager::default())
            // rmcp 자체 호스트 제한은 해제하고, 아래 axum Host/Origin 가드가 전 라우트에 일괄 적용된다.
            StreamableHttpServerConfig::default().disable_allowed_hosts(),
        );

    // MCP(/mcp)와 A2A(/a2a, /.well-known/agent-card.json)를 같은 axum app으로 병합한다.
    let merged = Router::new()
        .nest_service("/mcp", service)
        .merge(a2a_router);

    // 대시보드 쓰기 게이트(human-ping·deregister)용 토큰 사본: 원격 훅이 Bearer로 인증한다
    // (크로스머신 총감독, v2-43 비범위 해제 2026-07-10).
    let dash_token: Arc<Option<String>> = Arc::new(token.clone());

    let authed: Router = if let Some(tok) = token {
        let tok = Arc::new(tok);
        let bearer = middleware::from_fn(move |request: Request, next: Next| {
            let tok = tok.clone();
            async move {
                let auth = request
                    .headers()
                    .get(AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let expected = format!("Bearer {tok}");
                if constant_time_eq(auth.as_bytes(), expected.as_bytes()) {
                    next.run(request).await
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }
        });
        merged.layer(bearer)
    } else {
        merged
    };

    // 대시보드 라우트 조립. 설계 선택: 토큰이 설정되면 데이터 라우트(events·roster·health·
    // presence-timeline·search)와 goal을 인증 게이트 안에 넣는다. 브라우저는 /dashboard/login으로
    // HttpOnly 쿠키를 받아 쓰고(EventSource가 헤더를 못 붙이는 제약 해소), 비브라우저는 Bearer를
    // 쓴다. SPA 정적 자산과 login만 무인증으로 열어 로그인 화면 자체는 뜨게 한다. 토큰 미설정 시
    // 게이트는 열리지만, 그 경우 validate_serve_security가 loopback 바인드만 허용한다.
    // human/turn-ping·deregister는 훅 계약(loopback 신뢰 + 원격 Bearer)을 유지해 게이트 밖에 둔다.
    let dash_auth_token: Arc<Option<String>> = dash_token.clone();
    let dash_auth = {
        let tok = dash_auth_token.clone();
        middleware::from_fn(move |request: Request, next: Next| {
            let tok = tok.clone();
            async move {
                if dashboard_authorized(request.headers(), &tok) {
                    next.run(request).await
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        "대시보드 데이터는 토큰 인증이 필요합니다(Bearer 헤더 또는 /dashboard/login 쿠키).",
                    )
                        .into_response()
                }
            }
        })
    };
    let dashboard_data = Router::new()
        .route("/dashboard/events", get(dashboard_events_handler))
        .route("/dashboard/roster", get(dashboard_roster_handler))
        .route("/dashboard/health", get(dashboard_health_handler))
        .route(
            "/dashboard/presence-timeline",
            get(dashboard_presence_timeline_handler),
        )
        .route(
            "/dashboard/goal",
            axum::routing::post(dashboard_goal_handler),
        )
        .layer(dash_auth.clone());
    let mut dashboard = Router::new()
        .route(
            "/dashboard/login",
            axum::routing::post(dashboard_login_handler),
        )
        .route(
            "/dashboard/human-ping",
            axum::routing::post(dashboard_human_ping_handler),
        )
        .route(
            "/dashboard/turn-ping",
            axum::routing::post(dashboard_turn_ping_handler),
        )
        .route(
            "/dashboard/deregister",
            axum::routing::post(dashboard_deregister_handler),
        )
        .merge(dashboard_data);
    #[cfg(feature = "dashboard")]
    {
        // Vite base=/dashboard/라 에셋은 /dashboard/assets/*로 나가 events/roster와 경로 미충돌.
        dashboard = dashboard
            .route("/dashboard", get(dashboard_index))
            .route("/dashboard/favicon.svg", get(dashboard_favicon))
            .route("/dashboard/assets/{*path}", get(dashboard_asset));
    }
    #[cfg(not(feature = "dashboard"))]
    {
        dashboard = dashboard.route("/dashboard", get(dashboard_fallback_page));
    }
    // /dashboard/search는 store가 아니라 retriever를 state로 쓰므로 별도 서브라우터로 만들어 merge한다
    // (with_state 후 Router<()>가 되어 서로 다른 state의 라우터도 합쳐진다). 인증 게이트는 동일 적용.
    let search_router = Router::new()
        .route("/dashboard/search", get(dashboard_search_handler))
        .layer(dash_auth)
        .with_state(retriever_for_search);
    // Host/Origin 가드는 전 라우트(/mcp·/a2a·대시보드) 최외곽에 건다(DNS 리바인딩·cross-site 차단).
    let host_origin_guard = middleware::from_fn(|request: Request, next: Next| async move {
        if host_origin_allowed(request.headers()) {
            next.run(request).await
        } else {
            (
                StatusCode::FORBIDDEN,
                "허용되지 않은 Host/Origin입니다. IP 또는 localhost로 접속하세요.",
            )
                .into_response()
        }
    });
    let app = dashboard
        .with_state(a2a_store_for_dash)
        .layer(axum::Extension(dash_token))
        .merge(authed)
        .merge(search_router)
        .layer(host_origin_guard);

    #[cfg(feature = "dashboard")]
    eprintln!("[serve-mcp] HTTP MCP 서버 기동: {bound_addr} (대시보드 SPA: /dashboard)");
    #[cfg(not(feature = "dashboard"))]
    eprintln!(
        "[serve-mcp] HTTP MCP 서버 기동: {bound_addr} (대시보드: dashboard 피처 없이 빌드됨)"
    );
    // ConnectInfo(peer addr)로 /dashboard/goal의 loopback 판정을 하기 위해 connect-info make service를 쓴다.
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// 종결 task 보존기간(일, v2-45 P6b). 이보다 오래된 색인 종결 task는 기동 시 슬림화된다. §5-5:
/// 보존기간 > 재생 지평선 + 피드 창(최근 N건, 현재 200)이라 슬림화가 재생·피드를 침해하지 않는다.
#[cfg(feature = "serve")]
const TERMINAL_RETAIN_DAYS: u32 = 30;

// #138 B: 도메인별 서브모듈(순수 이동). 항목들은 glob으로 이 모듈 스코프에 유지되어
// 라우터 조립·테스트(`use super::*`)의 기존 경로가 그대로 해석된다.
mod assets;
mod feed;
mod guard;
mod read_api;
mod write_api;

use assets::*;
use feed::*;
pub use guard::validate_serve_security;
use guard::*;
use read_api::*;
use write_api::*;

#[cfg(test)]
mod tests;
