// opencode run --format json 엔진 러너(JSONL text/step_finish 파싱).

use super::exec::{ExecSpec, run_with_watchdog};
use super::{RunError, RunInput, RunMode, RunOutput, Runner};
use std::time::Duration;

/// `opencode run --format json` JSONL에서 (본문, 토큰)을 추출한다.
/// type=="text" → part.text 누적, type=="step_finish" → part.tokens.input/output 누적.
/// 비-JSON 라인은 무시.
pub(crate) fn parse_opencode_stream(stdout: &str) -> RunOutput {
    let mut texts: Vec<String> = Vec::new();
    let mut input_tokens: i64 = 0;
    let mut output_tokens: i64 = 0;

    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match event.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "text" => {
                if let Some(text) = event
                    .get("part")
                    .and_then(|p| p.get("text"))
                    .and_then(|v| v.as_str())
                    && !text.is_empty()
                {
                    texts.push(text.to_string());
                }
            }
            "step_finish" => {
                if let Some(tokens) = event.get("part").and_then(|p| p.get("tokens")) {
                    input_tokens += tokens.get("input").and_then(|v| v.as_i64()).unwrap_or(0);
                    output_tokens += tokens.get("output").and_then(|v| v.as_i64()).unwrap_or(0);
                }
            }
            _ => {}
        }
    }

    RunOutput {
        content: texts.join("").trim().to_string(),
        input_tokens,
        output_tokens,
    }
}

/// argv 한 항목의 개행(CR/LF)을 공백으로 평탄화한다.
/// Windows에서 실행 파일이 .bat/.cmd 셰임(npm 등)이면 Rust std가 cmd.exe 인젝션 방지
/// (CVE-2024-24576 하드닝)로 개행 포함 인자를 spawn 단계에서 거부한다
/// ("batch file arguments are invalid"). 프롬프트를 argv로 넘기는 opencode는
/// Write 가드 prefix의 구분 개행만으로도 매번 spawn이 실패하므로, argv 전체를
/// 단일행으로 만든다. 개행은 공백으로 대체돼 의미 손실은 최소다.
fn flatten_arg_newlines(s: &str) -> String {
    s.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

/// `opencode run` argv 조립.
/// 메시지는 positional arg로 전달(stdin 없음). claude와 달리 stdin 지원 미검증이라 argv를
/// 유지하되, Windows .cmd 셰임 spawn 거부를 막기 위해 개행을 평탄화한다(위 헬퍼 참조).
/// opencode stdin 지원 확인되면 claude와 동형으로 stdin 전환 검토.
/// opencode에는 검증된 read-only 강제 플래그가 없어 ReadOnly 모드는 run()에서 거부한다
/// (모드를 무시하고 쓰기/셸이 가능한 채로 read-only 레인에 태우지 않는다).
pub(crate) fn build_opencode_args(input: &RunInput, model: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec!["run".into(), "--format".into(), "json".into()];
    if let Some(m) = model {
        args.push("--model".into());
        args.push(flatten_arg_newlines(m));
    }
    args.push(flatten_arg_newlines(&format!(
        "{}{}",
        super::write_guard_prefix(input.mode),
        input.prompt
    )));
    args
}

/// opencode CLI 러너. `bin`은 실행 파일(기본 "opencode"). 미설치 시 spawn 에러(graceful).
pub struct OpencodeRunner {
    bin: String,
    model: Option<String>,
    idle_timeout: Duration,
}

impl OpencodeRunner {
    pub fn new() -> Self {
        Self {
            bin: "opencode".to_string(),
            model: None,
            idle_timeout: Duration::from_secs(600),
        }
    }
    /// 테스트용 실행 파일 경로 주입.
    pub fn with_bin(bin: &str) -> Self {
        Self {
            bin: bin.to_string(),
            model: None,
            idle_timeout: Duration::from_secs(600),
        }
    }
    /// 모델 설정(provider/model 형식).
    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }
    /// 테스트/설정용 idle 타임아웃 주입.
    pub fn with_idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = d;
        self
    }
}

impl Default for OpencodeRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl Runner for OpencodeRunner {
    fn run(&self, input: &RunInput) -> Result<RunOutput, RunError> {
        // read-only 강제 수단이 없는 러너를 read-only 레인에 태우면 이름과 실제 권한이
        // 어긋난다. 조용히 실행하지 않고 명확한 에러로 거부한다(write 레인에서만 사용 가능).
        if input.mode == RunMode::ReadOnly {
            return Err(RunError::Agent(
                "opencode 러너는 read-only 모드를 강제할 수 없어 거부합니다. write 레인에서 사용하거나 다른 러너를 선택하세요."
                    .to_string(),
            ));
        }
        let spec = ExecSpec {
            bin: self.bin.clone(),
            args: build_opencode_args(input, self.model.as_deref()),
            cwd: input.project_path.clone(),
            stdin: None,
            idle_timeout: self.idle_timeout,
            cancel: input.cancel.clone(),
            label: "opencode".to_string(),
            ..Default::default()
        };
        let stdout = run_with_watchdog(&spec)?;
        let out = parse_opencode_stream(&stdout);
        if out.content.is_empty() {
            return Err(RunError::Empty("opencode 응답 없음".into()));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{RunInput, RunMode};

    #[test]
    fn args_have_run_json_and_model() {
        let input = RunInput {
            prompt: "이 설계 어때?".into(),
            mode: RunMode::ReadOnly,
            ..Default::default()
        };
        let args = build_opencode_args(&input, Some("ollama-cloud/gemma3:4b"));
        let j = args.join(" ");
        assert!(j.contains("run") && j.contains("--format json"));
        assert!(j.contains("--model ollama-cloud/gemma3:4b"));
        assert!(args.last().map(|s| s.as_str()) == Some("이 설계 어때?"));
    }

    #[test]
    fn write_mode_args_have_no_newlines_for_cmd_shim() {
        // Windows .cmd 셰임은 개행 포함 argv를 spawn에서 거부한다(BatBadBut 하드닝).
        // Write 가드 prefix의 구분 개행과 다중행 프롬프트가 모두 평탄화돼야 한다.
        let input = RunInput {
            prompt: "첫 줄\n둘째 줄\r\n셋째 줄".into(),
            mode: RunMode::Write,
            ..Default::default()
        };
        let args = build_opencode_args(&input, Some("ollama-cloud/gemma3:4b"));
        for a in &args {
            assert!(!a.contains(['\r', '\n']), "argv에 개행 잔존: {a:?}");
        }
        let last = args.last().unwrap();
        assert!(last.contains("첫 줄 둘째 줄 셋째 줄"), "{last}");
        assert!(last.contains("[중요 규칙]"), "Write 가드 유지: {last}");
    }

    #[test]
    fn parse_extracts_text_and_tokens() {
        // 실측 JSONL 픽스처(3 이벤트).
        let out = concat!(
            r#"{"type":"step_start","part":{}}"#,
            "\n",
            r#"{"type":"text","part":{"type":"text","text":"안녕하세요."}}"#,
            "\n",
            r#"{"type":"step_finish","part":{"type":"step_finish","tokens":{"total":8694,"input":8690,"output":4}}}"#,
            "\n",
        );
        let r = parse_opencode_stream(out);
        assert_eq!(r.content, "안녕하세요.");
        assert_eq!(r.input_tokens, 8690);
        assert_eq!(r.output_tokens, 4);
    }

    // 무출력으로 sleep하는 가짜 실행파일을 tmp에 만들어 경로를 돌려준다(OS별, 형제 러너 claude/codex와 동형).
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
    fn readonly_mode_is_rejected_before_spawn() {
        // 존재하지 않는 bin이어도 spawn 에러가 아니라 read-only 거부 에러여야 한다
        // (거부가 spawn보다 먼저라는 순서 고정).
        let r = OpencodeRunner::with_bin("tuna-nonexistent-opencode-bin");
        let input = RunInput {
            prompt: "x".into(),
            mode: RunMode::ReadOnly,
            ..Default::default()
        };
        match r.run(&input) {
            Err(RunError::Agent(msg)) => assert!(msg.contains("read-only"), "{msg}"),
            other => panic!("read-only 거부(Agent)여야 함: {other:?}"),
        }
    }

    #[test]
    fn runner_propagates_timeout_via_helper() {
        // watchdog idle 타임아웃 실경로 커버(형제 러너와 동형): 무출력 sleep 바이너리 → Timeout.
        let bin = fake_sleep_bin("tuna_fake_sleep_opencode");
        let r = OpencodeRunner::with_bin(&bin).with_idle_timeout(Duration::from_millis(150));
        let input = RunInput {
            prompt: "x".into(),
            mode: RunMode::Write,
            ..Default::default()
        };
        assert!(matches!(r.run(&input), Err(RunError::Timeout(_))));
    }
}
