// A2A task lease: claim·lease 연장·만료 회수(claim-후-워커사망 자동 requeue).

use super::super::{CLAIM_LEASE_SECS, MAX_CLAIM_ATTEMPTS, SqliteStore};
use crate::store::a2a::{Message, Part, TaskEvent, TaskState};

impl SqliteStore {
    /// task를 조건부로 working 전이한다(claim). WHERE 절의 현재상태 가드가 상태머신을 저장소 계층에서
    /// 강제한다: submitted/input_required일 때만 성공하므로, 두 워커가 같은 task를 동시에 claim해도
    /// UPDATE 하나만 1행을 갱신하고 나머지는 0행으로 걸러진다(레이스 방지).
    /// status_message(=task 지시문)는 지우지 않고 그대로 둔다: requeue로 다시 submitted가 되면 새 워커가
    /// poll에서 이 지시문(msg)을 읽어 실행하므로, claim에서 지우면 재배달된 task가 빈 프롬프트가 된다.
    /// 같은 UPDATE에서 lease(claimed_at/lease_expires_at/claimed_by)를 세팅하고 attempt_count를
    /// 증가시켜, claim-후-워커사망 자동 requeue(expire_stale_claims)의 판단 근거를 남긴다. claimed_by는
    /// 하위호환을 위해 Option(호출자가 agent id를 안 넘기면 NULL). runner도 같은 순간 기록한다(v8,
    /// 어떤 러너 종류가 처리했는지 트레이스용, 호출자가 안 넘기면 NULL).
    /// claim_generation(v12 fencing token)도 같은 UPDATE에서 증가시키고 발급값을 반환한다.
    /// 같은 claimed_by로 재claim돼도 generation이 달라, 이전 실행의 늦은 complete/fail/extend를
    /// generation 대조로 구분할 수 있다. 전이 성공 시에만 Status 이벤트를 emit한다.
    pub fn try_claim_gen(
        &self,
        task_id: &str,
        claimed_by: Option<&str>,
        runner: Option<&str>,
    ) -> Result<i64, String> {
        let generation: i64 = match self.conn.query_row(
            "UPDATE tasks SET state=?2, updated_at=datetime('now'), \
             claimed_at=datetime('now'), \
             lease_expires_at=datetime('now', '+' || ?3 || ' seconds'), \
             claimed_by=?4, runner=?5, attempt_count=attempt_count + 1, \
             claim_generation=claim_generation + 1 \
             WHERE task_id=?1 AND state IN ('submitted','input_required') \
             RETURNING claim_generation",
            rusqlite::params![
                task_id,
                TaskState::Working.as_str(),
                CLAIM_LEASE_SECS,
                claimed_by,
                runner
            ],
            |row| row.get(0),
        ) {
            Ok(g) => g,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                return Err(format!(
                    "전이 불가: task_id={task_id} (현재 상태가 대상 아님)"
                ));
            }
            Err(e) => return Err(format!("sqlite: {e}")),
        };
        if let Some(task) = self.get_task(task_id)? {
            self.emit_task_event(TaskEvent::Status(task));
        }
        Ok(generation)
    }

    /// try_claim_gen의 generation 비반환 래퍼(내부 호출자·기존 경로용).
    pub fn try_claim(
        &self,
        task_id: &str,
        claimed_by: Option<&str>,
        runner: Option<&str>,
    ) -> Result<(), String> {
        self.try_claim_gen(task_id, claimed_by, runner).map(|_| ())
    }

    /// claim한 워커가 살아 있는 동안 자기 task의 lease를 갱신한다(장기 task가 실행 중 requeue되는 것
    /// 방지, v2-49 #6). working이고 claimed_by가 일치할 때만 lease_expires_at을 now+CLAIM_LEASE_SECS로
    /// 밀고 updated_at도 갱신한다(살아있는 워커의 task는 stuck 표시가 뜨지 않게). generation이
    /// Some이면 claim_generation까지 일치해야 한다(fencing: 재claim된 뒤 되살아난 이전 실행의
    /// 연장이 새 소유자의 lease를 밀지 못하게). 상태 전이가 아니라 keepalive라 이벤트는 emit하지
    /// 않는다(SSE 노이즈 방지). 대상이 아니면 affected!=1로 Err를 돌려, 워커가 이미
    /// requeue/재claim된 상황을 인지하게 한다.
    pub fn extend_lease_gen(
        &self,
        task_id: &str,
        claimed_by: &str,
        generation: Option<i64>,
    ) -> Result<(), String> {
        let affected = self
            .conn
            .execute(
                "UPDATE tasks SET \
                 lease_expires_at=datetime('now', '+' || ?2 || ' seconds'), \
                 updated_at=datetime('now') \
                 WHERE task_id=?1 AND state='working' AND claimed_by=?3 \
                 AND (?4 IS NULL OR claim_generation=?4)",
                rusqlite::params![task_id, CLAIM_LEASE_SECS, claimed_by, generation],
            )
            .map_err(|e| format!("sqlite: {e}"))?;
        if affected != 1 {
            return Err(format!(
                "lease 연장 불가: task_id={task_id} (working 아님, claimed_by 불일치 또는 generation 불일치)"
            ));
        }
        Ok(())
    }

    /// extend_lease_gen의 generation 생략 래퍼(하위호환 경로).
    pub fn extend_lease(&self, task_id: &str, claimed_by: &str) -> Result<(), String> {
        self.extend_lease_gen(task_id, claimed_by, None)
    }

    /// lease 만료된 working task를 회수한다. poll/list 경로의 지연 sweep과 서버 주기 sweep
    /// (mcp/server.rs, 60초)이 함께 호출한다. lease_expires_at이 지난 working 중
    /// attempt_count < MAX_CLAIM_ATTEMPTS면 submitted로 되돌리고(claim 필드 클리어,
    /// attempt_count와 claim_generation은 유지해 다음 claim에서 다시 증가), MAX 이상이면
    /// 무한 requeue를 막기 위해 failed로 격리하며 사유를 status_message에 기록한다
    /// (dispatcher가 get_task/watch-results로 격리 이유를 읽을 수 있게).
    /// status_message(지시문)는 requeue 쪽에서 건드리지 않는다: 재배달된 워커가 poll에서
    /// 그 지시문을 읽어 실행해야 하기 때문(try_claim이 지시문을 보존하는 것과 짝).
    /// 각 전이는 조건부 UPDATE(state='working' + 만료 재확인)라 조회와 갱신 사이의
    /// 경합(그 사이 연장·완료)에서는 0행으로 안전하게 건너뛴다. 전이마다 Status 이벤트를
    /// emit해 SSE 구독자가 poll 없이도 회수·격리를 본다. 회수·격리 합계 행 수를 반환한다.
    pub fn expire_stale_claims(&self) -> Result<usize, String> {
        let expired: Vec<(String, i64)> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT task_id, attempt_count FROM tasks \
                     WHERE state='working' AND lease_expires_at IS NOT NULL \
                     AND julianday('now') > julianday(lease_expires_at) \
                     ORDER BY lease_expires_at",
                )
                .map_err(|e| format!("sqlite: {e}"))?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(|e| format!("sqlite: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("sqlite: {e}"))?
        };
        let mut affected_total = 0usize;
        for (task_id, attempt_count) in expired {
            let affected = if attempt_count < MAX_CLAIM_ATTEMPTS {
                self.conn
                    .execute(
                        "UPDATE tasks SET state=?2, claimed_at=NULL, lease_expires_at=NULL, \
                         claimed_by=NULL, runner=NULL, updated_at=datetime('now') \
                         WHERE task_id=?1 AND state='working' AND lease_expires_at IS NOT NULL \
                         AND julianday('now') > julianday(lease_expires_at)",
                        rusqlite::params![task_id, TaskState::Submitted.as_str()],
                    )
                    .map_err(|e| format!("sqlite: {e}"))?
            } else {
                let reason = Message {
                    message_id: self.new_task_id()?,
                    role: "agent".to_string(),
                    parts: vec![Part {
                        text: Some(format!(
                            "lease 만료 회수 시도 상한({MAX_CLAIM_ATTEMPTS}회)에 도달해 격리됐습니다. \
                             워커가 claim 후 반복해서 응답 없이 사라졌습니다(시도 {attempt_count}회)."
                        )),
                        ..Default::default()
                    }],
                    task_id: Some(task_id.clone()),
                    context_id: None,
                };
                let message_json =
                    serde_json::to_string(&reason).map_err(|e| format!("json: {e}"))?;
                self.conn
                    .execute(
                        "UPDATE tasks SET state=?2, message_json=?3, updated_at=datetime('now') \
                         WHERE task_id=?1 AND state='working' AND lease_expires_at IS NOT NULL \
                         AND julianday('now') > julianday(lease_expires_at)",
                        rusqlite::params![task_id, TaskState::Failed.as_str(), message_json],
                    )
                    .map_err(|e| format!("sqlite: {e}"))?
            };
            if affected == 1 {
                affected_total += 1;
                if let Ok(Some(task)) = self.get_task(&task_id) {
                    self.emit_task_event(TaskEvent::Status(task));
                }
            }
        }
        Ok(affected_total)
    }
}
