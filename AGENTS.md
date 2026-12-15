# tunaRound — AGENTS.md

> 본 파일은 codex/gemini CLI 가 인식하는 시스템 지시 파일. Claude Code 는 `CLAUDE.md` 사용.

<!-- BEGIN tunaDocs:scaffold -->
이 영역은 tunaDocs 가 갱신. 사용자 customize 는 아래 sentinel 안에서만 진행.
<!-- END tunaDocs:scaffold -->

## 1. 프로젝트

사용자가 운전하는 세션(주로 Claude Code)을 지휘석으로 삼아 Codex·다른 머신의 에이전트에게 MCP/A2A로 작업을 위임하고 결과를 회수하는 사용자 주도 오케스트레이터. mesh 토론(라운드+사람 승인 게이트), SQLite+FTS5 한국어 검색/기억, presence 로스터, 웹 대시보드, 워커 노드, codex relay/inject 포함. Rust+tokio.
신뢰 경계: 신뢰할 수 있는 로컬/LAN 전제, 단일 공유 토큰, 평문 HTTP. 비-loopback 바인드는 토큰 필수(fail-closed). 잔여 리스크 목록은 `docs/reference/residual-risks.md`.

## 2. 핵심 규칙

- 답변 언어: 한국어 (사용자 환경 디폴트)
- 코드/식별자/경로: 원문 유지
- 신규 plan/prompt: 7필드 frontmatter 필수
- 사용자 customize 영역(`<!-- BEGIN user-customize -->`): 절대 덮어쓰기 X
- 개발 행동 규율(실험): `docs/reference/development-guidelines.md`

## 3. 문서 위치

- `docs/index.md` — 전체 진입점
- `docs/design/`: 설계 spec (v1 설계 기록은 역사 문서이며 현행 스펙이 아님. 현행 동작은 README와 `docs/reference/`)
- `docs/plans/` — 진행 중 plan
- `docs/reference/` — SSOT

## 4. 위임 패턴

- 구현(정확성 민감): Sonnet 서브에이전트 (codex 비사용)
- 벌크/초안(보일러플레이트·문서 초안·테스트 스캐폴드): tunaLlama `tuna_generate_code`/`tuna_refactor_code` 후 Opus 리뷰
- 스펙·리뷰·검증: Opus(메인)
- 상세: `.tuna-docs/routing.json`

<!-- BEGIN user-customize -->
<!-- 프로젝트별 사용자 customize. -->
<!-- END user-customize -->
