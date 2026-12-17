// 사람 주도 토론 오케스트레이터의 경계. 역할·프롬프트·라운드 구동.
pub mod prompt;
pub mod roles;

use std::collections::HashMap;

use crate::orchestrator::prompt::{PromptContext, build_round_prompt};
use crate::runner::{RunError, RunInput, RunMode, Runner};

/// 컨텍스트 전달 방식. Push(기본)=지금처럼 프롬프트에 직접 주입, Pull=포인터만 주고 에이전트가 도구로 당겨옴.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum ContextMode {
    #[default]
    Push,
    Pull,
}

/// pull(전사 당기기) 가능 좌석 판별. claude + codex.
/// codex exec는 read-only 샌드박스를 유지한 채로는 MCP 도구 승인이 불가(업스트림 openai/codex#24135)
/// 하므로, pull+ReadOnly 좌석에 한해 codex 러너가 --dangerously-bypass-approvals-and-sandbox로
/// 샌드박스를 풀고(유일 우회) read-only는 프롬프트 지시로 강제한다(codex의 강한 규칙 준수 활용).
pub fn is_mcp_capable(engine: &str) -> bool {
    matches!(engine, "claude" | "codex")
}

/// 토론 한 자리. 엔진(어떤 러너로 구동) + 역할 + 추가 지시.
#[derive(Debug, Clone)]
pub struct Participant {
    pub engine: String,
    pub role: Option<String>,
    pub instruction: String,
}

impl Participant {
    /// 전사 표기용 라벨(역할 있으면 "engine/role", 없으면 engine).
    pub fn label(&self) -> String {
        match &self.role {
            Some(r) => format!("{}/{}", self.engine, r),
            None => self.engine.clone(),
        }
    }
}

/// 한 발언. 계층 중립을 위해 정의는 crate::types에 두고 여기서 재export한다(store가 orchestrator를
/// import하지 않도록). 기존 `crate::orchestrator::Utterance` 경로는 이 재export로 그대로 유지된다.
pub use crate::types::Utterance;

/// 엔진 이름 → 러너 조회 경계. 오케스트레이터는 이 trait에만 의존한다.
pub trait RunnerRegistry {
    fn get(&self, engine: &str) -> Option<&dyn Runner>;
}

/// topic으로 관련 과거 맥락 슬라이스를 끌어오는 경계(RunnerRegistry와 동형, 비게이트).
pub trait ContextRetriever: Send + Sync {
    /// Ok(빈 벡터)=질의 빈 문자열·매칭 0건(정상). Err=1차 검색 경로의 DB 장애(호출자가 가시화, R7).
    fn retrieve(&self, query: &str, limit: usize) -> Result<Vec<Utterance>, String>;

    /// 현재 세션 컨텍스트로 분기 인지 검색(현재 세션 off-branch=버려진 분기를 디프리오리티, step 5b).
    /// 기본 구현은 retrieve에 위임한다(컨텍스트 미지원 impl은 동작 불변).
    fn retrieve_ctx(
        &self,
        query: &str,
        limit: usize,
        _current_session: &str,
    ) -> Result<Vec<Utterance>, String> {
        self.retrieve(query, limit)
    }

    /// 검색 디버그 출력(질의→토큰화→히트 score/유효성). /explain·search_context explain용(step 7).
    /// 기본 구현은 점수/토큰화 없이 결과 목록만(리치 버전은 SqliteRetriever가 제공).
    /// 사람이 읽는 디버그 문자열이라 오류도 텍스트에 녹인다(시그니처는 String 유지, R7).
    fn debug_retrieve(&self, query: &str, limit: usize, current_session: &str) -> String {
        let hits = match self.retrieve_ctx(query, limit, current_session) {
            Ok(h) => h,
            Err(e) => return format!("질의: {query}\n검색 오류: {e}"),
        };
        let mut out = format!("질의: {query}\n결과({}건):\n", hits.len());
        for u in &hits {
            let snippet: String = u.content.chars().take(60).collect();
            out.push_str(&format!("  {}: {}\n", u.speaker, snippet));
        }
        out
    }
}

/// 세션 전사를 읽어 오는 추상(코어를 백엔드로 노출하는 오케스트레이션 primitive).
pub trait TranscriptReader: Send + Sync {
    /// session_id의 활성 경로(root->head) 발언. max_turns=Some(n)이면 마지막 n턴만.
    /// Ok(빈 벡터)=세션 없음(정상). Err=세션 로드 중 DB 장애(호출자가 가시화, R7).
    fn read_transcript(
        &self,
        session_id: &str,
        max_turns: Option<usize>,
    ) -> Result<Vec<Utterance>, String>;
}

/// 세션 전사 끝(head 자식)에 발언을 추가하는 경계(원격 post_turn·front=core 병합용, Plan 27).
/// 구현은 DB를 id 권위로 삼아 증분 추가하므로 REPL과 외부 writer가 충돌 없이 공존한다.
pub trait TranscriptWriter: Send + Sync {
    /// session_id에 발언을 추가하고 새 msg_id를 반환한다.
    fn append_turn(&self, session_id: &str, speaker: &str, content: &str) -> Result<u64, String>;
}

/// 발언의 유효성 상태를 기록하는 경계(사람이 /supersede·/reject로 지정, step 5 HITL).
/// 미배선(--db 없음)이면 REPL이 안내만 한다.
pub trait ValiditySink: Send + Sync {
    fn set_validity(
        &self,
        session_id: &str,
        msg_id: u64,
        valid_state: &str,
        superseded_by: Option<u64>,
    ) -> Result<(), String>;
}

/// 발언의 큐레이션 메타(증류 요약 abstraction·검색 앵커 anchors)를 기록하는 경계.
/// 사람이 /annotate로 지정한다(큐레이션 레이어). ValiditySink와 직교한 관심사라 별도 trait로 둔다.
/// 미배선(--db 없음)이면 REPL이 안내만 한다. abstraction/anchors 중 None인 필드는 store가 기존 값을 보존한다.
pub trait AnnotationSink: Send + Sync {
    fn set_annotation(
        &self,
        session_id: &str,
        msg_id: u64,
        abstraction: Option<&str>,
        anchors: Option<&str>,
    ) -> Result<(), String>;
}

/// 로스터 좌석 요약(get_roster MCP 노출용). 원격 참가자가 토론 좌석 구성을 발견한다.
#[derive(Debug, Clone, PartialEq)]
pub struct RosterSeat {
    pub engine: String,
    pub role: Option<String>,
}

/// front=core 병합용: REPL이 코어 DB를 권위로 삼아 로드/추가하는 경계(Plan 27 옵션 B).
/// load_session은 외부 post_turn까지 포함한 최신 트리를, append_turn은 DB id 권위로 발언을 추가한다.
/// 이 경계가 연결되면 REPL은 매 라운드 DB를 adopt해 외부 쓰기와 충돌·클로버 없이 공존한다.
pub trait CoreSync: Send + Sync {
    fn load_session(&self, session_id: &str) -> Option<crate::types::ConversationSnapshot>;
    fn append_turn(&self, session_id: &str, speaker: &str, content: &str) -> Result<u64, String>;
}

/// HashMap 기반 기본 레지스트리. 테스트는 FakeRunner를 넣는다.
pub struct MapRegistry {
    runners: HashMap<String, Box<dyn Runner>>,
}

impl MapRegistry {
    pub fn new() -> Self {
        Self {
            runners: HashMap::new(),
        }
    }
    pub fn insert(&mut self, engine: &str, runner: Box<dyn Runner>) {
        self.runners.insert(engine.to_string(), runner);
    }
}

impl Default for MapRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl RunnerRegistry for MapRegistry {
    fn get(&self, engine: &str) -> Option<&dyn Runner> {
        self.runners.get(engine).map(|b| b.as_ref())
    }
}

/// run_round에 넘기는 라운드 맥락 인자 묶음. 파라미터 폭발 방지용.
pub struct RoundInput<'a> {
    /// 이전 라운드들의 발언 슬라이스(호출자가 recent_turns 적용 후 제공).
    pub prior: &'a [Utterance],
    /// 검색으로 끌어온 과거 맥락 슬라이스(비면 무영향, 동작 불변).
    pub retrieved: &'a [Utterance],
    /// 드롭된 옛 턴의 압축 요약(비면 이월 섹션 없음, behavior-preserving).
    pub carried: &'a str,
    /// 컨텍스트 전달 모드. Pull이고 MCP 가능 좌석이면 포인터 프롬프트로 대체.
    pub ctx_mode: ContextMode,
    /// 활성 전사 전체 발언 수(포인터 힌트용).
    pub transcript_len: usize,
}

/// pull(전사 당기기) 프롬프트 사용 여부를 판별한다(결함 #4). 기본은 ctx_mode=Pull이고 좌석이 MCP
/// 도구를 가졌을 때(is_mcp_capable)지만, codex의 Write 턴은 예외다: headless exec가 workspace-write
/// 샌드박스에서는 MCP 도구 승인이 통과되지 않아(openai/codex#24135) pull 포인터도 전사 인라인(push)도
/// 못 쓰는 상태가 될 수 있다. 그래서 codex+Write는 push로 폴백해 최소한 프롬프트 인라인 맥락을 준다.
/// claude는 Write에서도 --dangerously-skip-permissions로 도구를 쓸 수 있어 pull을 유지한다.
pub fn should_use_pull(ctx_mode: ContextMode, engine: &str, mode: RunMode) -> bool {
    if ctx_mode != ContextMode::Pull || !is_mcp_capable(engine) {
        return false;
    }
    !(engine == "codex" && mode == RunMode::Write)
}

/// 한 라운드를 구동한다. 사람 주도이므로 topic = 사용자 메시지.
/// 각 자리를 순서대로 호출하되, 뒤 자리는 같은 라운드 앞 응답을 본다(순차-인지).
/// mode는 호출자가 지정(말하기=ReadOnly, 사람이 지목한 쓰기 턴=Write).
/// 반환값은 (이번 라운드에서 완료된 발언 목록, 좌석 실패 시 에러)다(결함 #6). 좌석 하나가 실패해도
/// 이미 완료된 앞 좌석 발언은 폐기하지 않고 그대로 돌려주어, 호출자(Session::append_round)가
/// 완료분을 append하고 실패를 표면화할 수 있게 한다. 트리 append 자체는 여전히 호출자가 담당한다.
pub fn run_round(
    participants: &[Participant],
    topic: &str,
    registry: &dyn RunnerRegistry,
    mode: RunMode,
    input: RoundInput<'_>,
) -> (Vec<Utterance>, Option<RunError>) {
    let mut same_round: Vec<Utterance> = Vec::new();

    for part in participants {
        let pull = should_use_pull(input.ctx_mode, &part.engine, mode);
        let prompt = build_round_prompt(
            part,
            topic,
            PromptContext {
                prior: input.prior,
                same_round: &same_round,
                retrieved: input.retrieved,
                carried: input.carried,
                pull,
                transcript_len: input.transcript_len,
            },
        );
        eprintln!(
            "[ctx] seat={} mode={} prompt_chars={}",
            part.engine,
            if pull { "pull" } else { "push" },
            prompt.chars().count()
        );
        let runner = match registry.get(&part.engine) {
            Some(r) => r,
            None => {
                let e = RunError::Spawn(format!("엔진 러너 없음: {}", part.engine));
                return (same_round, Some(e));
            }
        };
        let run_input = RunInput {
            prompt,
            model: None,
            project_path: None,
            mode,
            pull,
            cancel: None,
        };
        match runner.run(&run_input) {
            Ok(out) => same_round.push(Utterance::new(part.label(), out.content)),
            Err(e) => return (same_round, Some(e)),
        }
    }

    (same_round, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{RunError, RunInput, RunMode, RunOutput, Runner};

    #[test]
    fn pull_capable_is_claude_and_codex() {
        // claude + codex가 pull 가능(codex는 bypass+지시로 read-only 유지). 나머지는 push 폴백.
        assert!(is_mcp_capable("claude"));
        assert!(is_mcp_capable("codex"));
        assert!(!is_mcp_capable("ollama"));
        assert!(!is_mcp_capable("opencode"));
    }

    // --- should_use_pull(결함 #4) ---

    #[test]
    fn should_use_pull_codex_write_falls_back_to_push() {
        // codex Write 턴은 MCP 도구 승인 갭(#24135)으로 pull이 아니라 push로 폴백.
        assert!(!should_use_pull(ContextMode::Pull, "codex", RunMode::Write));
    }

    #[test]
    fn should_use_pull_claude_write_stays_pull() {
        // claude는 --dangerously-skip-permissions라 Write에서도 pull 유지.
        assert!(should_use_pull(ContextMode::Pull, "claude", RunMode::Write));
    }

    #[test]
    fn should_use_pull_codex_readonly_stays_pull() {
        assert!(should_use_pull(
            ContextMode::Pull,
            "codex",
            RunMode::ReadOnly
        ));
    }

    #[test]
    fn should_use_pull_push_ctx_mode_is_never_pull() {
        assert!(!should_use_pull(
            ContextMode::Push,
            "claude",
            RunMode::ReadOnly
        ));
    }

    #[test]
    fn should_use_pull_non_mcp_engine_is_never_pull() {
        assert!(!should_use_pull(
            ContextMode::Pull,
            "ollama",
            RunMode::ReadOnly
        ));
    }

    // --- run_round 부분 성공 보존(결함 #6) ---

    struct SeatRunner {
        fail: bool,
    }
    impl Runner for SeatRunner {
        fn run(&self, _i: &RunInput) -> Result<RunOutput, RunError> {
            if self.fail {
                Err(RunError::Spawn("seat2 의도된 실패".into()))
            } else {
                Ok(RunOutput {
                    content: "seat1 응답".into(),
                    input_tokens: 0,
                    output_tokens: 0,
                })
            }
        }
    }

    #[test]
    fn run_round_preserves_completed_utterances_when_later_seat_fails() {
        let mut reg = MapRegistry::new();
        reg.insert("seat1", Box::new(SeatRunner { fail: false }));
        reg.insert("seat2", Box::new(SeatRunner { fail: true }));
        let participants = vec![
            Participant {
                engine: "seat1".into(),
                role: None,
                instruction: String::new(),
            },
            Participant {
                engine: "seat2".into(),
                role: None,
                instruction: String::new(),
            },
        ];
        let prior: Vec<Utterance> = Vec::new();
        let retrieved: Vec<Utterance> = Vec::new();
        let input = RoundInput {
            prior: &prior,
            retrieved: &retrieved,
            carried: "",
            ctx_mode: ContextMode::Push,
            transcript_len: 0,
        };
        let (round, err) = run_round(&participants, "주제", &reg, RunMode::ReadOnly, input);
        assert_eq!(
            round.len(),
            1,
            "먼저 완료된 좌석 발언이 보존돼야 함: {round:?}"
        );
        assert_eq!(round[0].content, "seat1 응답");
        assert!(err.is_some(), "2번 좌석 실패가 반환돼야 함");
    }
}
