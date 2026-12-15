// node.toml 워커 노드 설정(브로커 + 자동/감독 레인)의 파싱·검증·탐색. 세션 프로파일(config.rs)과 별개 도메인.

use serde::Deserialize;

// 경로 확장·후보 선택은 부모 모듈(config)의 공유 유틸을 재사용한다(자식 모듈은 부모의 private 항목 접근 가능).
use super::{
    cwd_config_trusted, expand_home, first_existing, token_env_allowed, url_host_is_loopback,
    valid_env_name,
};

fn default_node_core() -> String {
    "self".to_string()
}
fn default_lane_runner() -> String {
    "claude".to_string()
}
fn default_lane_interval() -> u64 {
    20
}

/// node.toml 최상위. 한 머신을 A2A 워커 노드로 만드는 설정(브로커 + 자동 레인들).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    /// "self"(이 머신이 브로커 호스팅) 또는 코어 `/mcp` URL.
    #[serde(default = "default_node_core")]
    pub core: String,
    /// core="self"일 때 브로커 바인드 주소(예: 0.0.0.0:8770).
    #[serde(default)]
    pub listen: Option<String>,
    /// bearer 토큰. "@env:NAME"이면 환경변수 참조(레포·설정에 평문 노출 회피).
    #[serde(default)]
    pub token: Option<String>,
    /// core="self"일 때 브로커 db 경로.
    #[serde(default)]
    pub db: Option<String>,
    /// 레인들(자동=헤드리스 워커 데몬, kind="supervised"=세션 부착 감독).
    #[serde(default)]
    pub lane: Vec<Lane>,
    /// 로드 출처가 cwd의 ./tunaround.node.toml인지(자동탐색으로 찾은 경우만 true).
    #[serde(skip)]
    pub from_cwd: bool,
    /// 로드한 파일 경로(출처 로그용).
    #[serde(skip)]
    pub source_path: Option<String>,
}

/// 레인 하나. work 서브커맨드 옵션을 config로 투영한 것.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lane {
    /// 이 레인의 agent id(이 앞 task만 처리).
    pub agent: String,
    /// 러너 종류(claude|codex|opencode|http|a2a).
    #[serde(default = "default_lane_runner")]
    pub runner: String,
    /// "read-only"(기본) | "write".
    #[serde(default)]
    pub mode: Option<String>,
    /// 러너 작업 디렉터리.
    #[serde(default)]
    pub project: Option<String>,
    /// 러너 모델(옵션).
    #[serde(default)]
    pub model: Option<String>,
    /// poll 간격 초(기본 20).
    #[serde(default = "default_lane_interval")]
    pub interval: u64,
    /// "supervised"면 세션 부착 감독 레인(node는 watcher 명령만 안내, 데몬화 안 함). 미지정=자동.
    #[serde(default)]
    pub kind: Option<String>,
    /// context_id -> project-path 매핑(work의 --context-map과 동일 형식).
    #[serde(default)]
    pub context_map: Option<String>,
    /// 로스터 발견용 태그(work의 --tags와 동일 형식 "k=v,k=v"). dispatcher가 to_selector로 이 레인
    /// 워커를 발견한다. 미지정이면 빈 태그로 등록(uuid/exact-id로만 라우팅 가능).
    #[serde(default)]
    pub tags: Option<String>,
    /// runner="http" 전용 base URL.
    #[serde(default)]
    pub http_base_url: Option<String>,
    /// runner="http" 전용 API 키(OpenAI 호환 엔드포인트 인증). 브로커 토큰(core/token)과 분리되어
    /// 있어, 이 값이 없으면 외부 LLM 엔드포인트로 브로커 토큰이 새지 않고 무헤더로 보낸다.
    #[serde(default)]
    pub http_api_key: Option<String>,
    /// runner="a2a" 전용 카드 URL.
    #[serde(default)]
    pub a2a_card: Option<String>,
    /// runner="a2a" 전용 외부 토큰.
    #[serde(default)]
    pub a2a_token: Option<String>,
}

impl Lane {
    /// 감독 레인(세션 부착 대상)인가. kind가 "supervised"면 true, 미지정 또는 "auto"면 false(자동 레인).
    pub fn is_supervised(&self) -> bool {
        self.kind.as_deref() == Some("supervised")
    }
    /// write 모드 여부(mode="write"만 true, 그 외/미지정=read-only).
    pub fn is_write(&self) -> bool {
        self.mode.as_deref() == Some("write")
    }
}

/// init이 ~/.tunaround/config에 넣는 토큰 placeholder. dotenv 폴백이 이 값을 실토큰으로 오인하지
/// 않도록 파서가 걸러낸다(스캐폴더 cli_node와 단일 소스).
pub const TOKEN_PLACEHOLDER: &str = "여기에-실제-토큰-넣기";

/// 토큰 값이 실제로 쓸 수 있는 값인지 검증한다. 빈 값·공백뿐인 값·알려진 placeholder는 거부한다.
/// placeholder를 실토큰으로 받아들이면 누구나 아는 문자열이 인증 토큰이 되는 fail-open이 된다.
pub fn validate_token_value(token: &str) -> Result<(), String> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err("토큰이 비어 있습니다. 실제 토큰 값을 설정하세요.".to_string());
    }
    const PLACEHOLDERS: &[&str] = &[
        TOKEN_PLACEHOLDER,
        "<TOKEN>",
        "your-token-here",
        "changeme",
        "change-me",
    ];
    if PLACEHOLDERS.iter().any(|p| trimmed.eq_ignore_ascii_case(p)) {
        return Err(format!(
            "토큰이 placeholder({trimmed}) 그대로입니다. 실제 비밀 토큰으로 교체하세요."
        ));
    }
    Ok(())
}

/// dotenv 형식(KEY=VALUE, `#` 주석) 텍스트에서 var 값을 찾는다(순수 함수). 빈 값·placeholder는
/// None(미설정과 동일 취급). **의미론은 같은 파일을 읽는 정본 파서(훅 .claude/hooks/tuna_arm.py·
/// restart 스크립트)와 정렬한다**(적대 리뷰 major: 파서가 어긋나면 같은 파일에서 훅·데몬과
/// node/doctor가 다른 토큰을 읽는 조용한 401이 생긴다): ① BOM 제거(Windows 편집기) ② 중복 키는
/// last-wins ③ 따옴표는 짝 맞는 1쌍만 벗기고 내용 리터럴 보존 ④ 무따옴표 값은 " #" 인라인 주석 절단.
///
/// 알려진 quirk(정본과 동일해 의도적으로 유지): 따옴표 값 뒤 인라인 주석(`K="x" # 메모`)은 끝
/// 따옴표 불일치로 무따옴표 분기에 떨어져 `"x"`(따옴표 포함)가 된다. tuna_arm.py:46-52가 정확히
/// 같은 결과를 내므로 여기서 단독으로 "고치면" 소비자별 토큰 불일치를 재생산한다(gemini 제안 기각
/// 근거). 손보려면 세 파서(py·rs·ps1)를 한 변경으로 함께 바꿔야 한다.
pub fn parse_dotenv_var(content: &str, var: &str) -> Option<String> {
    let content = content.trim_start_matches('\u{feff}');
    let mut last: Option<String> = None;
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim() != var {
            continue;
        }
        let v = v.trim();
        let quoted = v.len() >= 2
            && ((v.starts_with('"') && v.ends_with('"'))
                || (v.starts_with('\'') && v.ends_with('\'')));
        let val = if quoted {
            v[1..v.len() - 1].to_string()
        } else {
            match v.find(" #") {
                Some(i) => v[..i].trim_end().to_string(),
                None => v.to_string(),
            }
        };
        last = Some(val);
    }
    last.filter(|v| !v.is_empty() && v != TOKEN_PLACEHOLDER)
}

/// 토큰 문자열을 해석한다. "@env:NAME"이면 그 환경변수(없으면 ~/.tunaround/config dotenv 폴백)를,
/// 아니면 평문을 그대로 쓴다. None이면 Ok(None)이다.
///
/// 해석 실패는 무인증 강등이 아니라 Err다: 설정을 지목했는데 값이 없으면 브로커가 조용히
/// 무토큰으로 뜨는 사고가 되므로 호출부가 기동을 중단해야 한다. cwd 자동탐색 설정(from_cwd)은
/// 허용목록(TUNA_*/TUNAROUND_*) 밖 env 참조를 거부한다(레포에 심긴 설정의 임의 비밀 전송 차단).
pub fn resolve_node_token(token: Option<&str>, from_cwd: bool) -> Result<Option<String>, String> {
    resolve_node_token_with(token, from_cwd, || {
        std::fs::read_to_string(crate::config::expand_home("~/.tunaround/config")).ok()
    })
}

/// resolve_node_token의 본체(config 파일 읽기를 주입받아 테스트 가능).
fn resolve_node_token_with(
    token: Option<&str>,
    from_cwd: bool,
    read_config: impl FnOnce() -> Option<String>,
) -> Result<Option<String>, String> {
    let Some(raw) = token else {
        return Ok(None);
    };
    match raw.strip_prefix("@env:") {
        Some(var) => {
            if !valid_env_name(var) {
                return Err(format!(
                    "token = \"@env:{var}\"의 환경변수 이름이 유효하지 않습니다."
                ));
            }
            if from_cwd && !token_env_allowed(var) {
                return Err(format!(
                    "현재 디렉터리 node 설정의 token = \"@env:{var}\"는 허용목록(TUNA_*/TUNAROUND_*)                      밖이라 거부합니다. 설정을 홈(~/.tunaround/node.toml)으로 옮기거나 --config로 명시하세요."
                ));
            }
            let from_env = std::env::var(var).ok().filter(|v| !v.is_empty());
            let value = match from_env {
                Some(v) => Some(v),
                None => read_config().and_then(|c| parse_dotenv_var(&c, var)),
            };
            match value {
                Some(v) => {
                    validate_token_value(&v).map_err(|e| {
                        format!("token = \"@env:{var}\"의 값이 유효하지 않습니다: {e}")
                    })?;
                    Ok(Some(v))
                }
                None => Err(format!(
                    "token = \"@env:{var}\"이지만 환경변수 {var}도 ~/.tunaround/config의 {var}도                      설정되지 않았습니다. 무인증으로 강등하지 않고 기동을 중단합니다.                      둘 중 한 곳에 {var}를 설정하세요."
                )),
            }
        }
        None => {
            validate_token_value(raw)
                .map_err(|e| format!("node 설정의 token이 유효하지 않습니다: {e}"))?;
            Ok(Some(raw.to_string()))
        }
    }
}

/// NodeConfig 의미 검증. 특히 `kind` 오타를 거부한다: 알 수 없는 값이 조용히 자동 레인으로
/// 강등되면(mode="write"와 겹칠 때) 사람 승인 게이트를 우회하므로, 모호하면 실행 대신 거부한다(fail-safe).
fn validate_node_config(cfg: &NodeConfig) -> Result<(), String> {
    if let Some(tok) = &cfg.token {
        match tok.strip_prefix("@env:") {
            Some(var) if !valid_env_name(var) => {
                return Err(format!(
                    "token = \"@env:{var}\"의 환경변수 이름이 유효하지 않습니다."
                ));
            }
            Some(_) => {}
            None => validate_token_value(tok)
                .map_err(|e| format!("node 설정의 token이 유효하지 않습니다: {e}"))?,
        }
    }
    for l in &cfg.lane {
        for (field, value) in [
            ("http_api_key", &l.http_api_key),
            ("a2a_token", &l.a2a_token),
        ] {
            if let Some(v) = value {
                validate_token_value(v).map_err(|e| {
                    format!("lane '{}'의 {field}가 유효하지 않습니다: {e}", l.agent)
                })?;
            }
        }
        if let Some(k) = &l.kind
            && k != "supervised"
            && k != "auto"
        {
            return Err(format!(
                "lane '{}'의 kind '{}'가 유효하지 않습니다(auto|supervised만 허용). \
                 오타가 감독 레인을 자동 실행으로 강등시키는 사고를 막기 위해 거부합니다.",
                l.agent, k
            ));
        }
    }
    Ok(())
}

/// TOML 문자열을 NodeConfig로 파싱하고 의미 검증한다.
pub fn parse_node_config(text: &str) -> Result<NodeConfig, String> {
    let cfg: NodeConfig = toml::from_str(text).map_err(|e| format!("node 설정 파싱 실패: {e}"))?;
    validate_node_config(&cfg)?;
    Ok(cfg)
}

/// node.toml 탐색. 우선순위: 명시(`--config`) > `./tunaround.node.toml` > `~/.tunaround/node.toml`.
pub fn discover_node_config_path(explicit: Option<&str>) -> Result<Option<String>, String> {
    if let Some(p) = explicit {
        return if std::path::Path::new(p).is_file() {
            Ok(Some(p.to_string()))
        } else {
            Err(format!("node 설정 파일을 찾을 수 없습니다: {p}"))
        };
    }
    let candidates = vec![
        "tunaround.node.toml".to_string(),
        expand_home("~/.tunaround/node.toml"),
    ];
    Ok(first_existing(&candidates))
}

/// node 설정을 읽는다. 세션 프로파일과 달리 node는 설정이 필수라, 못 찾으면 안내 에러를 반환한다.
/// 로드 출처를 로그로 남기고, cwd 자동탐색 파일은 핵심 필드(core·listen·레인)를 경고로 드러낸다.
/// cwd 설정이 원격 core로 env 토큰을 보내는 조합은 명시 신뢰 없이는 거부한다.
pub fn load_node_config(explicit: Option<&str>) -> Result<NodeConfig, String> {
    match discover_node_config_path(explicit)? {
        Some(path) => {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("node 설정 읽기 실패 ({path}): {e}"))?;
            let mut cfg = parse_node_config(&text)?;
            cfg.from_cwd = explicit.is_none() && path == "tunaround.node.toml";
            cfg.source_path = Some(path.clone());
            if cfg.from_cwd {
                let shown = std::fs::canonicalize(&path)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| path.clone());
                eprintln!(
                    "[node] 경고: 현재 디렉터리의 node 설정을 자동 로드합니다: {shown}                      (core={}, listen={}, 레인 {}개)",
                    cfg.core,
                    cfg.listen.as_deref().unwrap_or("(기본 127.0.0.1:8770)"),
                    cfg.lane.len()
                );
                for l in &cfg.lane {
                    eprintln!(
                        "[node]   lane '{}': runner={}, mode={}, project={}",
                        l.agent,
                        l.runner,
                        l.mode.as_deref().unwrap_or("read-only"),
                        l.project.as_deref().unwrap_or("(cwd)")
                    );
                }
                if cfg.core != "self"
                    && !url_host_is_loopback(&cfg.core)
                    && cfg.token.as_deref().is_some_and(|t| t.starts_with("@env:"))
                    && !cwd_config_trusted()
                {
                    return Err(format!(
                        "현재 디렉터리 node 설정이 환경변수 토큰을 원격 core({})로 보내려 합니다.                          이 설정을 신뢰하면 TUNAROUND_TRUST_CWD_CONFIG=1을 설정해 다시 실행하세요.                          신뢰할 수 없으면 ./tunaround.node.toml을 제거하세요.",
                        cfg.core
                    ));
                }
            } else {
                eprintln!("[node] 설정 로드: {path}");
            }
            Ok(cfg)
        }
        None => Err(
            "node 설정이 없습니다. `tunaround init`으로 생성하거나 --config로 지정하세요."
                .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // 부모 모듈(config)의 공용 ENV_LOCK을 공유해 profile 테스트와 함께 직렬화한다(set_var 전역 UB 방지, gemini 지적).
    use crate::config::ENV_LOCK;

    #[test]
    fn parse_node_config_full_with_lanes_and_defaults() {
        let toml_text = r#"
core = "self"
listen = "0.0.0.0:8770"
token = "@env:TUNAROUND_TOKEN"
db = "~/.tunaround/broker.db"

[[lane]]
agent = "mac-worker"
runner = "codex"
mode = "write"
project = "~/repos/x"
tags = "machine=mac,runner=codex,role=worker"

[[lane]]
agent = "mac-claude"
kind = "supervised"
"#;
        let cfg = parse_node_config(toml_text).expect("파싱 성공");
        assert_eq!(cfg.core, "self");
        assert_eq!(cfg.listen.as_deref(), Some("0.0.0.0:8770"));
        assert_eq!(cfg.lane.len(), 2);

        let auto = &cfg.lane[0];
        assert_eq!(auto.agent, "mac-worker");
        assert_eq!(auto.runner, "codex");
        assert!(auto.is_write());
        assert!(!auto.is_supervised());
        assert_eq!(auto.interval, 20, "interval 기본 20");
        assert_eq!(
            auto.tags.as_deref(),
            Some("machine=mac,runner=codex,role=worker"),
            "lane 태그 파싱"
        );

        let sup = &cfg.lane[1];
        assert!(sup.is_supervised());
        assert!(!sup.is_write(), "mode 미지정 = read-only");
        assert_eq!(sup.runner, "claude", "runner 기본 claude");
        assert_eq!(sup.tags, None, "tags 미지정 = None");
    }

    #[test]
    fn parse_node_config_core_defaults_to_self() {
        // core 미지정이면 "self"(이 머신이 브로커).
        let cfg = parse_node_config("[[lane]]\nagent = \"w\"\n").expect("파싱 성공");
        assert_eq!(cfg.core, "self");
        assert_eq!(cfg.lane.len(), 1);
        assert_eq!(cfg.lane[0].agent, "w");
    }

    #[test]
    fn parse_node_config_missing_agent_errors() {
        // lane에 agent 없으면 파싱 에러(필수 필드).
        assert!(parse_node_config("[[lane]]\nrunner = \"claude\"\n").is_err());
    }

    #[test]
    fn parse_node_config_rejects_unknown_kind() {
        // 오타 kind는 거부(감독 레인이 조용히 자동 실행으로 강등되는 사고 방지, coderabbit 보안 지적).
        let err =
            parse_node_config("[[lane]]\nagent = \"w\"\nkind = \"supervized\"\n").unwrap_err();
        assert!(err.contains("kind"), "에러 메시지: {err}");
        // 정상 값은 통과.
        assert!(parse_node_config("[[lane]]\nagent = \"w\"\nkind = \"auto\"\n").is_ok());
        assert!(parse_node_config("[[lane]]\nagent = \"w\"\nkind = \"supervised\"\n").is_ok());
    }

    #[test]
    fn resolve_node_token_env_plain_and_none() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(resolve_node_token(None, false).unwrap(), None);
        assert_eq!(
            resolve_node_token(Some("plain-token"), false).unwrap(),
            Some("plain-token".to_string())
        );

        unsafe {
            std::env::set_var("TUNAROUND_TEST_NODE_TOK_XYZ", "from-env-node");
        }
        assert_eq!(
            resolve_node_token(Some("@env:TUNAROUND_TEST_NODE_TOK_XYZ"), false).unwrap(),
            Some("from-env-node".to_string())
        );
        // 없는 env는 무인증 강등이 아니라 Err(기동 중단)다.
        assert!(resolve_node_token(Some("@env:TUNAROUND_TEST_NODE_TOK_ABSENT"), false).is_err());
        unsafe {
            std::env::remove_var("TUNAROUND_TEST_NODE_TOK_XYZ");
        }
    }

    #[test]
    fn resolve_node_token_empty_env_is_error() {
        // "@env:NAME"인데 env가 빈 문자열이면(설정은 됐으나 값 없음) 무인증 강등이 아니라
        // Err다(기동 중단). Some("")을 반환하던 옛 동작으로 돌아가지 않는다.
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::set_var("TUNAROUND_TEST_NODE_TOK_EMPTY", "");
        }
        assert!(resolve_node_token(Some("@env:TUNAROUND_TEST_NODE_TOK_EMPTY"), false).is_err());
        unsafe {
            std::env::remove_var("TUNAROUND_TEST_NODE_TOK_EMPTY");
        }
    }

    #[test]
    fn parse_dotenv_var_skips_comments_placeholder_and_strips_quotes() {
        let content =
            "# 주석 TUNA_BROKER_TOKEN=comment\nTUNA_AUTOARM=1\nTUNA_BROKER_TOKEN=\"real-tok\"\n";
        assert_eq!(
            parse_dotenv_var(content, "TUNA_BROKER_TOKEN").as_deref(),
            Some("real-tok"),
            "따옴표 벗김 + 주석 스킵"
        );
        assert_eq!(parse_dotenv_var(content, "TUNA_MACHINE"), None, "없는 키");
        // placeholder는 미설정과 동일(실토큰 오인 금지 - init 스캐폴드 미기입 상태).
        let ph = format!("TUNA_BROKER_TOKEN={TOKEN_PLACEHOLDER}\n");
        assert_eq!(parse_dotenv_var(&ph, "TUNA_BROKER_TOKEN"), None);
        // 빈 값도 미설정.
        assert_eq!(
            parse_dotenv_var("TUNA_BROKER_TOKEN=\n", "TUNA_BROKER_TOKEN"),
            None
        );
    }

    #[test]
    fn parse_dotenv_var_matches_hook_parser_semantics() {
        // 적대 리뷰 major: 훅(tuna_arm.py)·restart 스크립트와 의미론 정렬 3종.
        // ① 중복 키 = last-wins(토큰 로테이션 시 파일 끝에 새 줄을 추가하는 관용).
        let dup = "TUNA_BROKER_TOKEN=old-tok\nTUNA_BROKER_TOKEN=new-tok\n";
        assert_eq!(
            parse_dotenv_var(dup, "TUNA_BROKER_TOKEN").as_deref(),
            Some("new-tok")
        );
        // ② 무따옴표 값의 " #" 인라인 주석 절단 / 따옴표 값은 리터럴 보존('#' 포함).
        assert_eq!(
            parse_dotenv_var("TUNA_BROKER_TOKEN=abc # 메모\n", "TUNA_BROKER_TOKEN").as_deref(),
            Some("abc")
        );
        assert_eq!(
            parse_dotenv_var("TUNA_BROKER_TOKEN=\"abc # 리터럴\"\n", "TUNA_BROKER_TOKEN")
                .as_deref(),
            Some("abc # 리터럴")
        );
        // ③ BOM(Windows 편집기)이 첫 키를 오염시키지 않는다.
        assert_eq!(
            parse_dotenv_var("\u{feff}TUNA_BROKER_TOKEN=tok\n", "TUNA_BROKER_TOKEN").as_deref(),
            Some("tok")
        );
        // 짝 안 맞는 따옴표는 벗기지 않는다(값 그대로).
        assert_eq!(
            parse_dotenv_var("TUNA_BROKER_TOKEN=\"half\n", "TUNA_BROKER_TOKEN").as_deref(),
            Some("\"half")
        );
    }

    #[test]
    fn resolve_node_token_falls_back_to_config_file_env_wins() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file = Some("TUNA_TEST_FALLBACK_TOK=from-file\n".to_string());
        // env 미설정 → 파일 폴백(v2-54 P2).
        assert_eq!(
            resolve_node_token_with(Some("@env:TUNA_TEST_FALLBACK_TOK"), false, || file.clone())
                .unwrap(),
            Some("from-file".to_string())
        );
        // env가 있으면 env가 이긴다(명시적 셸 설정 우선).
        unsafe {
            std::env::set_var("TUNA_TEST_FALLBACK_TOK", "from-env");
        }
        assert_eq!(
            resolve_node_token_with(Some("@env:TUNA_TEST_FALLBACK_TOK"), false, || file.clone())
                .unwrap(),
            Some("from-env".to_string())
        );
        unsafe {
            std::env::remove_var("TUNA_TEST_FALLBACK_TOK");
        }
        // 빈 env는 미설정과 동일 취급이라 파일이 이긴다("비어있지 않은 env가 우선" 계약 고정).
        unsafe {
            std::env::set_var("TUNA_TEST_FALLBACK_TOK", "");
        }
        assert_eq!(
            resolve_node_token_with(Some("@env:TUNA_TEST_FALLBACK_TOK"), false, || file.clone())
                .unwrap(),
            Some("from-file".to_string())
        );
        unsafe {
            std::env::remove_var("TUNA_TEST_FALLBACK_TOK");
        }
        // 양쪽 다 없으면 Err(기동 중단).
        assert!(
            resolve_node_token_with(Some("@env:TUNA_TEST_FALLBACK_TOK"), false, || None).is_err()
        );
    }

    #[test]
    fn parse_node_config_lane_http_api_key() {
        // http_api_key는 브로커 토큰(core token)과 분리된 필드: 미지정=None, 지정 시 그대로 파싱.
        let toml_text = r#"
[[lane]]
agent = "http-lane"
runner = "http"
http_base_url = "http://localhost:11434"
http_api_key = "sk-local-only"

[[lane]]
agent = "no-key-lane"
runner = "http"
http_base_url = "http://localhost:11434"
"#;
        let cfg = parse_node_config(toml_text).expect("파싱 성공");
        assert_eq!(cfg.lane[0].http_api_key.as_deref(), Some("sk-local-only"));
        assert_eq!(
            cfg.lane[1].http_api_key, None,
            "http_api_key 미지정 = None(브로커 토큰 재사용 금지)"
        );
    }

    #[test]
    fn parse_node_config_rejects_unknown_fields_and_placeholder_tokens() {
        // 오타 키는 조용히 무시되지 않는다(fail-open 방지).
        assert!(parse_node_config("tokne = \"x\"\n").is_err());
        assert!(parse_node_config("[[lane]]\nagent = \"w\"\nmod = \"write\"\n").is_err());
        // 빈/placeholder 토큰 거부(최상위·레인 키 모두).
        assert!(parse_node_config("token = \"\"\n").is_err());
        assert!(parse_node_config("token = \"changeme\"\n").is_err());
        assert!(parse_node_config("[[lane]]\nagent = \"w\"\nhttp_api_key = \"\"\n").is_err());
        assert!(parse_node_config("[[lane]]\nagent = \"w\"\na2a_token = \"<TOKEN>\"\n").is_err());
        // @env 참조 자체는 값 검증 대상이 아니다(해석 시점에 검증).
        assert!(parse_node_config("token = \"@env:TUNA_BROKER_TOKEN\"\n").is_ok());
    }

    #[test]
    fn cwd_node_token_env_allowlist() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "should-not-leak");
        }
        // cwd 설정의 허용목록 밖 env 참조는 거부, 홈/명시 설정은 허용한다.
        assert!(
            resolve_node_token_with(Some("@env:AWS_SECRET_ACCESS_KEY"), true, || None).is_err()
        );
        assert_eq!(
            resolve_node_token_with(Some("@env:AWS_SECRET_ACCESS_KEY"), false, || None)
                .unwrap()
                .as_deref(),
            Some("should-not-leak")
        );
        unsafe {
            std::env::remove_var("AWS_SECRET_ACCESS_KEY");
        }
    }
}
