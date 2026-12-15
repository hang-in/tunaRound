// Claude Code를 stream-json으로 구동하는 러너. argv·NDJSON 파서·ClaudeRunner.

use super::exec::{ExecSpec, run_with_watchdog};
use super::{RunError, RunInput, RunMode, RunOutput, Runner};
use std::time::Duration;

/// `claude -p` argv 조립. 프롬프트는 stdin으로 전달한다(argv 아님). `-p`/`--print`는 불리언
/// 플래그이고 claude가 stdin 파이프를 정식 지원한다(`echo prompt | claude -p`, --help 실측).
/// Windows npm 셰임(.cmd) + 개행 포함 프롬프트가 `Command::spawn`을 거부(BatBadBut 하드닝)하고,
/// 긴 프롬프트가 32K 커맨드라인 한계를 넘는 문제를 codex 러너와 동형으로 회피한다.
/// 모드에 따라 도구 권한을 분리한다(쓰기 하드 분리). 실측 플래그는 Step 1 참조.
/// Step 1 실측(2026-06-29): claude --help 확인.
///   Write    → --dangerously-skip-permissions (모든 권한 우회)
///   ReadOnly → --disallowedTools Write,Edit,Bash (쓰기 도구 차단)
/// mcp_config가 Some(json)이면 --mcp-config <json>을 args에 추가한다.
fn build_claude_args(input: &RunInput, mcp_config: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-p".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
    ];
    match input.mode {
        RunMode::Write => args.push("--dangerously-skip-permissions".into()),
        RunMode::ReadOnly => {
            args.push("--disallowedTools".into());
            args.push("Write,Edit,Bash".into());
            // 헤드리스 -p 모드는 미승인 도구를 자동 거부하므로, MCP 검색/전사 도구가 있으면
            // 그 둘만 명시 허용한다(쓰기 차단은 유지 = read-only 안전성 보존).
            if mcp_config.is_some() {
                args.push("--allowedTools".into());
                args.push(
                    "mcp__tuna-search__search_context,mcp__tuna-search__read_transcript".into(),
                );
            }
        }
    }
    if let Some(model) = &input.model {
        args.push("--model".into());
        args.push(model.clone());
    }
    if let Some(json) = mcp_config {
        args.push("--mcp-config".into());
        args.push(json.to_string());
    }
    args
}

/// claude stream-json NDJSON에서 최종 결과를 뽑는다.
/// `result` 라인의 content + 토큰(INV-3: top-level total → nested usage fallback).
/// is_error → Err(Agent), result 라인 없음 → Err(Empty). 비-JSON 라인은 무시.
pub(crate) fn parse_claude_stream(stdout: &str) -> Result<RunOutput, RunError> {
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if ev.get("type").and_then(|v| v.as_str()) != Some("result") {
            continue;
        }
        let result_text = ev
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if ev
            .get("is_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return Err(RunError::Agent(result_text));
        }
        let usage = ev.get("usage");
        let pick = |top: &str, nested: &str| -> i64 {
            ev.get(top)
                .and_then(|v| v.as_i64())
                .or_else(|| usage.and_then(|u| u.get(nested)).and_then(|v| v.as_i64()))
                .unwrap_or(0)
        };
        return Ok(RunOutput {
            content: result_text,
            input_tokens: pick("total_input_tokens", "input_tokens"),
            output_tokens: pick("total_output_tokens", "output_tokens"),
        });
    }
    Err(RunError::Empty("claude result 라인 없음".into()))
}

/// Claude Code 러너. `bin`은 실행 파일 경로(테스트는 가짜 스크립트). 프롬프트는 stdin으로 전달한다.
pub struct ClaudeRunner {
    bin: String,
    idle_timeout: Duration,
    /// 검색 MCP 서버에 넘길 DB 경로. Some이면 run() 시 --mcp-config로 self-exe stdio spawn을 배선한다.
    search_db: Option<String>,
    /// MCP spawn 시 전달할 세션 id. Some이면 args에 --session-id <sid>를 추가한다.
    search_session: Option<String>,
    /// 원격 HTTP MCP 서버 URL. Some이면 stdio spawn 대신 HTTP config로 배선(search_db보다 우선).
    search_url: Option<String>,
    /// HTTP MCP 서버 bearer 토큰. search_url Some일 때 Authorization 헤더로 전달한다.
    search_token: Option<String>,
}

impl ClaudeRunner {
    pub fn new() -> Self {
        Self {
            bin: "claude".to_string(),
            idle_timeout: Duration::from_secs(600),
            search_db: None,
            search_session: None,
            search_url: None,
            search_token: None,
        }
    }
    pub fn with_bin(bin: &str) -> Self {
        Self {
            bin: bin.to_string(),
            idle_timeout: Duration::from_secs(600),
            search_db: None,
            search_session: None,
            search_url: None,
            search_token: None,
        }
    }
    /// 테스트/설정용 idle 타임아웃 주입.
    pub fn with_idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = d;
        self
    }
    /// 검색 MCP 서버 DB 경로 주입. Some이면 claude에 --mcp-config로 self-exe를 spawn하도록 배선한다.
    pub fn with_search_db(mut self, db: Option<String>) -> Self {
        self.search_db = db;
        self
    }
    /// MCP 서버 spawn 시 사용할 세션 id 주입. Some이면 --session-id <sid>를 args에 추가한다.
    pub fn with_search_session(mut self, session: Option<String>) -> Self {
        self.search_session = session;
        self
    }
    /// 원격 HTTP MCP 서버 URL + bearer 토큰 주입. url이 Some이면 stdio spawn 대신 HTTP config를 사용한다.
    /// token이 None이면 Authorization 헤더를 생략한다. url이 Some이면 search_db보다 우선한다.
    pub fn with_search_url(mut self, url: Option<String>, token: Option<String>) -> Self {
        self.search_url = url;
        self.search_token = token;
        self
    }
}

/// claude가 원격 HTTP MCP bearer 토큰을 읽어올 환경변수 이름(config엔 `${이름}` 참조만,
/// 값은 자식 env로 주입해 argv 노출을 막는다. codex 러너와 같은 이름으로 통일).
const BEARER_TOKEN_ENV: &str = "TUNA_SEARCH_TOKEN";

impl Default for ClaudeRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeRunner {
    /// 검색 MCP 배선(config JSON + 자식 env)을 조립한다(search_url 우선, 없으면 search_db
    /// 기반 self-exe stdio spawn). self-exe spawn args는 `mcp-search` 서브커맨드 형태
    /// (레거시 `--mcp-search` 플래그 아님, main.rs와 계약 동기).
    /// bearer 토큰은 config JSON에 실지 않는다: --mcp-config argv는 ps로 읽을 수 있어
    /// 토큰이 노출되기 때문이다. 대신 claude의 환경변수 확장(`${VAR}`)으로 헤더를
    /// 참조하고 실제 값은 자식 env로만 주입한다(codex bearer_token_env_var와 동형).
    /// 순수 조립이라 테스트 가능(프로세스 spawn과 분리).
    fn build_mcp_wiring(&self) -> (Option<String>, Vec<(String, String)>) {
        if let Some(url) = &self.search_url {
            let mut child_env: Vec<(String, String)> = Vec::new();
            let server_val = if let Some(tok) = &self.search_token {
                child_env.push((BEARER_TOKEN_ENV.to_string(), tok.clone()));
                serde_json::json!({
                    "type": "http",
                    "url": url,
                    "headers": { "Authorization": format!("Bearer ${{{BEARER_TOKEN_ENV}}}") }
                })
            } else {
                serde_json::json!({ "type": "http", "url": url })
            };
            let v = serde_json::json!({ "mcpServers": { "tuna-search": server_val } });
            (Some(v.to_string()), child_env)
        } else {
            let config = self.search_db.as_ref().map(|db| {
                let exe = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.to_str().map(String::from))
                    .unwrap_or_else(|| "tunaround".into());
                let mut mcp_args = vec![
                    serde_json::Value::String("mcp-search".into()),
                    serde_json::Value::String("--db".into()),
                    serde_json::Value::String(db.clone()),
                ];
                if let Some(sid) = &self.search_session {
                    mcp_args.push(serde_json::Value::String("--session-id".into()));
                    mcp_args.push(serde_json::Value::String(sid.clone()));
                }
                let v = serde_json::json!({
                    "mcpServers": {
                        "tuna-search": {
                            "command": exe,
                            "args": mcp_args
                        }
                    }
                });
                v.to_string()
            });
            (config, Vec::new())
        }
    }
}

/// stdin으로 넘길 프롬프트 전문을 조립한다. Write 모드면 민감 path 수정금지 지시
/// (WRITE_GUARD_DIRECTIVE)를 prepend한다(behavioral 가드레일, B2). ReadOnly면
/// write_guard_prefix가 빈 문자열이라 프롬프트 그대로. argv에는 프롬프트를 넣지 않는다(위 build_claude_args
/// 참조 - 가드 적용 위치가 argv에서 stdin으로 그대로 이동, 이중 삽입·유실 없음).
fn build_claude_stdin(input: &RunInput) -> String {
    let prefix = super::write_guard_prefix(input.mode);
    // ReadOnly 등 prefix가 빈 경우 format! 재할당 없이 프롬프트를 그대로 쓴다(gemini medium).
    if prefix.is_empty() {
        input.prompt.clone()
    } else {
        format!("{prefix}{}", input.prompt)
    }
}

impl Runner for ClaudeRunner {
    fn run(&self, input: &RunInput) -> Result<RunOutput, RunError> {
        // search_url이 Some이면 HTTP MCP config를 생성한다(search_db보다 우선).
        // search_url이 None이고 search_db가 Some이면 기존 stdio self-exe spawn config를 사용한다.
        let (mcp_json, child_env) = self.build_mcp_wiring();
        let spec = ExecSpec {
            bin: self.bin.clone(),
            args: build_claude_args(input, mcp_json.as_deref()),
            cwd: input.project_path.clone(),
            stdin: Some(build_claude_stdin(input)),
            idle_timeout: self.idle_timeout,
            cancel: input.cancel.clone(),
            label: "claude".to_string(),
            env: child_env,
            ..Default::default()
        };
        let stdout = run_with_watchdog(&spec)?;
        parse_claude_stream(&stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_takes_result_line_content_and_tokens() {
        let stdout = concat!(
            r#"{"type":"system"}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"중간"}]}}"#,
            "\n",
            r#"{"type":"result","result":"최종 결론입니다.","total_input_tokens":10,"total_output_tokens":20}"#,
            "\n",
        );
        let out = parse_claude_stream(stdout).expect("ok");
        assert_eq!(out.content, "최종 결론입니다.");
        assert_eq!(out.input_tokens, 10);
        assert_eq!(out.output_tokens, 20);
    }

    #[test]
    fn parse_token_fallback_to_nested_usage() {
        let stdout = concat!(
            r#"{"type":"result","result":"답","usage":{"input_tokens":3,"output_tokens":4}}"#,
            "\n",
        );
        let out = parse_claude_stream(stdout).expect("ok");
        assert_eq!(out.input_tokens, 3);
        assert_eq!(out.output_tokens, 4);
    }

    #[test]
    fn parse_is_error_returns_agent_err() {
        let stdout = concat!(
            r#"{"type":"result","is_error":true,"result":"rate limit"}"#,
            "\n",
        );
        let err = parse_claude_stream(stdout).unwrap_err();
        assert_eq!(err, RunError::Agent("rate limit".into()));
    }

    #[test]
    fn parse_no_result_line_returns_empty_err() {
        let stdout = r#"{"type":"system"}"#;
        assert!(matches!(
            parse_claude_stream(stdout),
            Err(RunError::Empty(_))
        ));
    }

    #[test]
    fn args_have_stream_json_and_no_prompt() {
        // 프롬프트는 argv에 없다(stdin으로 전달). -p는 불리언 플래그로만 남는다.
        let input = RunInput {
            prompt: "이 설계 어떤가요?".into(),
            mode: RunMode::ReadOnly,
            ..Default::default()
        };
        let args = build_claude_args(&input, None);
        let joined = args.join(" ");
        assert!(args.iter().any(|a| a == "-p"), "-p 플래그 없음: {args:?}");
        assert!(joined.contains("--output-format stream-json"));
        assert!(
            !args.iter().any(|a| a.contains("이 설계 어떤가요?")),
            "프롬프트가 argv에 남아있음(이중 삽입 위험): {args:?}"
        );
    }

    #[test]
    fn run_stdin_carries_prompt_matching_argv_absence() {
        // 러너 run()이 조립하는 stdin에 프롬프트가 실려야 한다(argv엔 없음, 이중 삽입 방지).
        let input = RunInput {
            prompt: "긴 개행\n포함 프롬프트".into(),
            mode: RunMode::ReadOnly,
            ..Default::default()
        };
        let stdin = build_claude_stdin(&input);
        assert_eq!(stdin, "긴 개행\n포함 프롬프트");
        let args = build_claude_args(&input, None);
        assert!(
            !args.iter().any(|a| a.contains("긴 개행")),
            "프롬프트가 argv에도 들어감(이중 삽입): {args:?}"
        );
    }

    #[test]
    fn args_write_mode_skips_permissions() {
        let input = RunInput {
            prompt: "p".into(),
            model: Some("claude-x".into()),
            mode: RunMode::Write,
            ..Default::default()
        };
        let joined = build_claude_args(&input, None).join(" ");
        assert!(joined.contains("--dangerously-skip-permissions"));
        assert!(joined.contains("--model claude-x"));
    }

    #[test]
    fn stdin_write_mode_prompt_includes_write_guard_directive() {
        // B2: Write 모드 stdin 프롬프트에 민감 path 수정금지 지시가 prepend되어야 한다(가드 적용
        // 위치가 argv에서 stdin으로 이동, 유실 없이 그대로 붙음). args에는 가드가 없어야 한다(이중 삽입 방지).
        let input = RunInput {
            prompt: "설정 파일 고쳐줘".into(),
            mode: RunMode::Write,
            ..Default::default()
        };
        let stdin = build_claude_stdin(&input);
        assert!(
            stdin.contains("생성·수정·삭제"),
            "Write 모드 stdin에 가드 지시 없음: {stdin}"
        );
        assert!(stdin.contains("설정 파일 고쳐줘"));
        let args = build_claude_args(&input, None);
        assert!(
            !args.iter().any(|a| a.contains("생성·수정·삭제")),
            "가드 지시가 argv에도 남아있음(이중 삽입): {args:?}"
        );
    }

    #[test]
    fn stdin_readonly_mode_prompt_excludes_write_guard_directive() {
        // ReadOnly는 가드 지시가 없어야 한다(기존 동작 불변).
        let input = RunInput {
            prompt: "이 코드 설명해줘".into(),
            mode: RunMode::ReadOnly,
            ..Default::default()
        };
        let stdin = build_claude_stdin(&input);
        assert_eq!(stdin, "이 코드 설명해줘");
        assert!(!stdin.contains("생성·수정·삭제"));
    }

    #[test]
    fn args_with_mcp_config_appends_flag() {
        let input = RunInput {
            prompt: "q".into(),
            mode: RunMode::ReadOnly,
            ..Default::default()
        };
        let json = r#"{"mcpServers":{"tuna-search":{"command":"/usr/bin/tunaround","args":["mcp-search","--db","/tmp/t.db"]}}}"#;
        let args = build_claude_args(&input, Some(json));
        let joined = args.join(" ");
        assert!(
            joined.contains("--mcp-config"),
            "mcp-config 플래그 없음: {joined}"
        );
        assert!(joined.contains("tuna-search"), "서버 이름 없음: {joined}");
        // None일 때는 포함되지 않는다.
        let args_none = build_claude_args(&input, None);
        assert!(
            !args_none.join(" ").contains("--mcp-config"),
            "--mcp-config가 None인데 포함됨"
        );
    }

    #[test]
    fn with_search_url_token_goes_to_env_not_argv_config() {
        // 회귀 가드: bearer 토큰이 --mcp-config argv(JSON)에 실리면 ps로 읽힌다.
        // config에는 ${TUNA_SEARCH_TOKEN} 참조만, 실제 값은 자식 env로만 가야 한다.
        let url = "http://127.0.0.1:8080/mcp";
        let tok = "mysecret";
        let runner = ClaudeRunner::new().with_search_url(Some(url.into()), Some(tok.into()));
        let (json, env) = runner.build_mcp_wiring();
        let json = json.expect("search_url 설정 시 Some");
        assert!(json.contains("\"type\":\"http\""), "type:http 없음: {json}");
        assert!(json.contains(url), "url 없음: {json}");
        assert!(
            json.contains("Bearer ${TUNA_SEARCH_TOKEN}"),
            "env 참조 헤더 없음: {json}"
        );
        assert!(
            !json.contains(tok),
            "토큰 원문이 config(argv)에 있음: {json}"
        );
        assert_eq!(
            env,
            vec![("TUNA_SEARCH_TOKEN".to_string(), tok.to_string())],
            "토큰은 자식 env로만 주입"
        );
        // argv 전체에도 토큰이 없어야 한다.
        let input = RunInput {
            prompt: "q".into(),
            mode: RunMode::ReadOnly,
            ..Default::default()
        };
        let args = build_claude_args(&input, Some(&json));
        assert!(
            !args.iter().any(|a| a.contains(tok)),
            "토큰이 argv에 있음: {args:?}"
        );
    }

    #[test]
    fn with_search_url_no_token_omits_headers_and_env() {
        let url = "http://127.0.0.1:8080/mcp";
        let runner = ClaudeRunner::new().with_search_url(Some(url.into()), None);
        let (json, env) = runner.build_mcp_wiring();
        let json = json.expect("search_url 설정 시 Some");
        assert!(
            !json.contains("Authorization"),
            "headers가 있으면 안 됨: {json}"
        );
        assert!(env.is_empty(), "토큰 없으면 env 주입도 없음");
    }

    #[test]
    fn search_url_takes_priority_over_search_db() {
        let url = "http://127.0.0.1:9090/mcp";
        let runner = ClaudeRunner::new()
            .with_search_db(Some("/tmp/fallback.db".into()))
            .with_search_url(Some(url.into()), None);
        let (json, _) = runner.build_mcp_wiring();
        let json = json.expect("search_url 설정 시 Some");
        assert!(json.contains(url), "url 우선: {json}");
        assert!(
            !json.contains("command"),
            "url 우선 시 command가 없어야 함: {json}"
        );
    }

    #[test]
    fn search_db_only_produces_stdio_config() {
        let runner = ClaudeRunner::new().with_search_db(Some("/tmp/x.db".into()));
        let (json, env) = runner.build_mcp_wiring();
        let json = json.expect("search_db 설정 시 Some");
        assert!(
            json.contains("command"),
            "stdio config에 command 없음: {json}"
        );
        assert!(
            !json.contains("\"type\":\"http\""),
            "stdio config에 type:http 있으면 안 됨"
        );
        assert!(env.is_empty());
    }

    #[test]
    fn build_mcp_wiring_with_search_db_uses_mcp_search_subcommand_form() {
        // 회귀 가드: main.rs가 --mcp-search 플래그에서 `mcp-search` 서브커맨드로 바뀌었으므로,
        // claude가 self-exe로 spawn하는 MCP config args도 서브커맨드 형태여야 한다(레거시 플래그 잔존 금지).
        let runner = ClaudeRunner::new().with_search_db(Some("/tmp/x.db".into()));
        let (json, _) = runner.build_mcp_wiring();
        let json = json.expect("search_db 설정 시 Some");
        assert!(
            json.contains("\"mcp-search\""),
            "mcp-search 서브커맨드 형태 없음: {json}"
        );
        assert!(
            !json.contains("--mcp-search"),
            "레거시 --mcp-search 플래그 잔존: {json}"
        );
    }

    #[test]
    fn runner_with_search_session_includes_session_id_in_mcp_config() {
        let runner = ClaudeRunner::new()
            .with_search_db(Some("/tmp/test.db".into()))
            .with_search_session(Some("my-session-42".into()));
        let (json, _) = runner.build_mcp_wiring();
        let json = json.expect("search_db 설정 시 Some");
        assert!(
            json.contains("--session-id"),
            "--session-id가 MCP config에 없음: {json}"
        );
        assert!(
            json.contains("my-session-42"),
            "세션 id가 MCP config에 없음: {json}"
        );
        // search_session 미설정 시 --session-id가 붙지 않는다.
        let runner_no_session = ClaudeRunner::new().with_search_db(Some("/tmp/test.db".into()));
        let (json2, _) = runner_no_session.build_mcp_wiring();
        assert!(
            !json2.expect("Some").contains("--session-id"),
            "세션 미설정인데 --session-id가 있음"
        );
    }

    // 무출력으로 sleep하는 가짜 실행파일을 tmp에 만들어 경로를 돌려준다(OS별).
    #[cfg(unix)]
    fn fake_sleep_bin(name: &str) -> String {
        let p = std::env::temp_dir().join(format!("{name}.sh"));
        std::fs::write(&p, "#!/bin/sh\nexec sleep 5\n").unwrap();
        let _ = std::process::Command::new("chmod")
            .args(["+x", p.to_str().unwrap()])
            .status();
        p.to_str().unwrap().to_string()
    }
    #[cfg(windows)]
    fn fake_sleep_bin(name: &str) -> String {
        // .cmd는 Command가 cmd.exe로 래핑 실행한다(rustc>=1.77.2). ping으로 무출력 sleep.
        let p = std::env::temp_dir().join(format!("{name}.cmd"));
        std::fs::write(&p, "@ping -n 6 127.0.0.1 > nul\r\n").unwrap();
        p.to_str().unwrap().to_string()
    }

    #[test]
    fn runner_propagates_timeout_via_helper() {
        let bin = fake_sleep_bin("tuna_fake_sleep_claude");
        let r =
            ClaudeRunner::with_bin(&bin).with_idle_timeout(std::time::Duration::from_millis(150));
        let input = RunInput {
            prompt: "x".into(),
            mode: RunMode::ReadOnly,
            ..Default::default()
        };
        assert!(matches!(r.run(&input), Err(RunError::Timeout(_))));
    }
}
