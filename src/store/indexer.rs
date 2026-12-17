// 메시지 트리를 검색 인덱스(SQLite/FTS)에 미러링하는 인덱서 추상화.

/// 메시지 트리를 검색 인덱스에 반영하는 추상화(append 후 fire-and-forget 미러 패턴).
pub trait MessageIndexer: Send + Sync {
    /// 현재 전체 트리를 인덱스에 persist한다(전량 교체 의미론). 중립 snapshot을 받아 구현이 영속 DTO로 변환.
    fn persist(&self, session_id: &str, snap: &crate::types::ConversationSnapshot);
}

#[cfg(feature = "sqlite")]
pub use sqlite_indexer::SqliteIndexer;

#[cfg(feature = "sqlite")]
mod sqlite_indexer {
    use super::*;
    use crate::store::StoredSession; // persist가 중립 snapshot을 영속 DTO로 변환할 때만 필요(sqlite 전용).
    use crate::store::sqlite::SqliteStore;

    /// SqliteStore + 선-토크나이즈 closure + 선택적 Embedder를 묶은 인덱서.
    /// rusqlite::Connection은 Send이지만 Sync가 아니므로 Mutex로 감싸 Sync를 충족한다.
    pub struct SqliteIndexer {
        store: std::sync::Mutex<SqliteStore>,
        tok: Box<dyn Fn(&str) -> String + Send + Sync>,
        embedder: Option<Box<dyn crate::store::embedding::Embedder>>,
        /// 세션별 마지막으로 저장에 성공한 스냅샷. 다음 저장 때 DB가 그 상태 그대로인지
        /// 대조해 동시 REPL·외부 writer의 변경을 낡은 스냅샷으로 덮지 않기 위한 기준이다.
        last_persisted: std::sync::Mutex<std::collections::HashMap<String, StoredSession>>,
        /// 검색 인덱스 정체성. 비어 있으면 확인을 생략한다(테스트·레거시 구성).
        identity: crate::store::index_identity::IndexIdentity,
        /// 이미 출력한 정체성 경고. persist마다 같은 경고를 반복하지 않기 위함이다.
        identity_warned: std::sync::Mutex<std::collections::HashSet<String>>,
    }
    impl SqliteIndexer {
        /// embedder=None이면 FTS 단독(기존 동작 불변). Some이면 FTS 색인 후 벡터도 색인(best-effort).
        pub fn new(
            store: SqliteStore,
            tok: Box<dyn Fn(&str) -> String + Send + Sync>,
            embedder: Option<Box<dyn crate::store::embedding::Embedder>>,
        ) -> Self {
            Self {
                store: std::sync::Mutex::new(store),
                tok,
                embedder,
                last_persisted: std::sync::Mutex::new(std::collections::HashMap::new()),
                identity: crate::store::index_identity::IndexIdentity::default(),
                identity_warned: std::sync::Mutex::new(std::collections::HashSet::new()),
            }
        }

        /// 검색 인덱스 정체성을 설정한다. persist 때 DB 기록과 대조해 불일치를 경고한다.
        pub fn with_index_identity(
            mut self,
            identity: crate::store::index_identity::IndexIdentity,
        ) -> Self {
            self.identity = identity;
            self
        }

        /// 정체성을 DB와 대조하고 새 경고만 출력한다. 확인 실패는 색인을 막지 않는다.
        fn check_identity(&self, store: &SqliteStore) {
            let identity = self
                .identity
                .clone()
                .with_embedder(self.embedder.as_deref());
            match identity.check_and_record(store, false) {
                Ok(warnings) => {
                    let mut warned = match self.identity_warned.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    for w in warnings {
                        if warned.insert(w.clone()) {
                            eprintln!("[tunaRound] {w}");
                        }
                    }
                }
                Err(e) => eprintln!("[tunaRound] 인덱스 정체성 확인 실패: {e}"),
            }
        }
    }
    impl MessageIndexer for SqliteIndexer {
        fn persist(&self, session_id: &str, snap: &crate::types::ConversationSnapshot) {
            // 중립 snapshot → 영속 DTO 변환(저수준 SQLite 매핑은 StoredSession 유지 = 오라클 불변, v2-52 ⑤).
            let ss = StoredSession::from(snap);
            // best-effort: 색인 실패는 토론 흐름을 막지 않는다(eprintln 경고).
            let store = match self.store.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            self.check_identity(&store);
            let expected = {
                let guard = match self.last_persisted.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                guard.get(session_id).cloned()
            };
            match store.save_session_guarded(session_id, &ss, expected.as_ref(), |t| (self.tok)(t))
            {
                Ok(crate::store::sqlite::SaveSessionOutcome::Saved) => {
                    let mut guard = match self.last_persisted.lock() {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    guard.insert(session_id.to_string(), ss.clone());
                }
                Ok(crate::store::sqlite::SaveSessionOutcome::Conflict) => {
                    // DB 전사가 내 스냅샷과 발산했다. 덮으면 기존 전사가 사라지므로
                    // 저장을 건너뛰고 경고만 남긴다. 벡터 색인도 함께 중단한다.
                    eprintln!(
                        "[tunaRound] 세션 '{session_id}'의 DB 전사가 현재 스냅샷과 달라 저장을 건너뜁니다. \
                         기존 전사 보존을 위해 덮어쓰지 않았습니다. 새 대화는 다른 --session id로 시작하세요."
                    );
                    return;
                }
                Err(e) => {
                    // FTS 저장이 실패하면 벡터 색인도 중단한다. messages에 없는 발언의
                    // 벡터만 남는 불일치를 막기 위함이다.
                    eprintln!("[tunaRound] SQLite 색인 실패(벡터 색인 중단): {e}");
                    return;
                }
            }
            // 벡터 색인: embedder 있으면 best-effort(실패해도 토론 흐름 불중단).
            if let Some(emb) = &self.embedder
                && let Err(e) = store.index_vectors(session_id, &ss, emb.as_ref())
            {
                eprintln!("[tunaRound] 벡터 색인 실패(best-effort): {e}");
            }
            // 임베딩 후에는 차원을 알 수 있으므로 정체성을 한 번 더 대조·기록한다.
            if self.embedder.is_some() {
                self.check_identity(&store);
            }
        }
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use crate::store::sqlite::SqliteStore;
    use crate::store::{StoredMessage, StoredSession};

    #[test]
    fn indexer_persists_and_is_searchable() {
        let dir = std::env::temp_dir();
        let path = dir.join("tuna_idx_rt.db");
        let _ = std::fs::remove_file(&path); // 깨끗한 시작.
        let p = path.to_str().unwrap();
        let store = SqliteStore::open(p).unwrap();
        let idx = SqliteIndexer::new(store, Box::new(|t: &str| t.to_string()), None);
        let ss = StoredSession {
            messages: vec![StoredMessage {
                id: 1,
                parent_id: None,
                speaker: "claude".into(),
                content: "검색 시스템".into(),
            }],
            head: Some(1),
        };
        idx.persist("s1", &ss.into());
        // 같은 파일 DB를 다시 열어 색인 확인.
        let reopened = SqliteStore::open(p).unwrap();
        let hits = reopened.search("검색", 10).unwrap();
        assert!(hits.iter().any(|h| h.session_id == "s1" && h.msg_id == 1));
        let _ = std::fs::remove_file(&path);
    }

    fn temp_db(tag: &str) -> (std::path::PathBuf, String) {
        let path = std::env::temp_dir().join(format!("tuna_idx_{tag}_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let p = path.to_str().unwrap().to_string();
        (path, p)
    }

    fn msg(id: u64, parent_id: Option<u64>, content: &str) -> StoredMessage {
        StoredMessage {
            id,
            parent_id,
            speaker: "claude".into(),
            content: content.into(),
        }
    }

    #[test]
    fn persist_empty_or_divergent_snapshot_does_not_wipe_existing_session() {
        // 재현(발견 8): --db만으로 재실행해 빈 스냅샷으로 시작한 REPL이 첫 라운드
        // persist로 기존 default 세션 전사를 전량 교체하면 안 된다.
        let (path, p) = temp_db("wipe");
        let store = SqliteStore::open(&p).unwrap();
        let existing = StoredSession {
            messages: vec![
                msg(1, None, "기존 발언 하나"),
                msg(2, Some(1), "기존 발언 둘"),
            ],
            head: Some(2),
        };
        store
            .save_session("default", &existing, |t| t.to_string())
            .unwrap();
        let idx = SqliteIndexer::new(store, Box::new(|t: &str| t.to_string()), None);

        // 빈 스냅샷 persist는 기존 전사를 지우지 않는다.
        let empty = StoredSession {
            messages: vec![],
            head: None,
        };
        idx.persist("default", &empty.into());
        let reopened = SqliteStore::open(&p).unwrap();
        assert_eq!(
            reopened.load_session("default").unwrap().unwrap().messages,
            existing.messages,
            "빈 스냅샷이 기존 세션을 지우면 안 됨"
        );

        // 같은 msg_id에 다른 내용인 발산 스냅샷(새 대화)도 기존 전사를 교체하지 않는다.
        let divergent = StoredSession {
            messages: vec![msg(1, None, "새 대화 발언")],
            head: Some(1),
        };
        idx.persist("default", &divergent.into());
        assert_eq!(
            reopened.load_session("default").unwrap().unwrap().messages,
            existing.messages,
            "발산 스냅샷이 기존 세션을 교체하면 안 됨"
        );

        // 기존 전사를 seed한 스냅샷에 발언을 더한 정상 경로는 저장된다.
        let mut grown = existing.clone();
        grown.messages.push(msg(3, Some(2), "이어진 발언"));
        grown.head = Some(3);
        idx.persist("default", &grown.clone().into());
        assert_eq!(
            reopened.load_session("default").unwrap().unwrap().messages,
            grown.messages,
            "seed 후 이어 쓴 스냅샷은 저장돼야 함"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn persist_detects_concurrent_writer_and_preserves_db() {
        // 동시 REPL lost update 감지: 내가 마지막으로 저장한 뒤 다른 writer가 DB를
        // 바꿨으면, 내 낡은 스냅샷 persist가 그 변경을 덮지 않고 건너뛴다.
        let (path, p) = temp_db("concurrent");
        let store = SqliteStore::open(&p).unwrap();
        let idx = SqliteIndexer::new(store, Box::new(|t: &str| t.to_string()), None);
        let first = StoredSession {
            messages: vec![msg(1, None, "첫 발언")],
            head: Some(1),
        };
        idx.persist("default", &first.into());

        // 다른 REPL이 같은 세션에 발언을 추가한다.
        let other = SqliteStore::open(&p).unwrap();
        other
            .append_turn("default", "codex", "동시 발언", |t| t.to_string())
            .unwrap();

        // 내 인메모리 트리는 동시 발언을 모른 채 id 2에 다른 내용을 쓴다.
        let stale = StoredSession {
            messages: vec![msg(1, None, "첫 발언"), msg(2, Some(1), "내 발언")],
            head: Some(2),
        };
        idx.persist("default", &stale.into());
        let back = other.load_session("default").unwrap().unwrap();
        assert_eq!(back.messages.len(), 2);
        assert_eq!(
            back.messages[1].content, "동시 발언",
            "동시 writer의 발언이 낡은 스냅샷에 덮이면 안 됨"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fts_save_failure_stops_vector_indexing() {
        // 재현(발견 9): FTS 저장이 실패했는데 벡터 색인까지 진행하면 messages에
        // 없는 발언의 벡터가 남는다. FTS insert를 트리거로 실패시켜 재현한다.
        struct CountingEmbedder(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl crate::store::embedding::Embedder for CountingEmbedder {
            fn embed(&self, _text: &str) -> Result<Vec<f32>, String> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(vec![0.1_f32; 8])
            }
            fn dim(&self) -> usize {
                8
            }
            fn model_id(&self) -> String {
                "counting".into()
            }
        }

        let (path, p) = temp_db("fts_fail");
        let store = SqliteStore::open(&p).unwrap();
        let raw = rusqlite::Connection::open(&p).unwrap();
        // FTS 가상 테이블에는 트리거를 걸 수 없어, 테이블 자체를 지워 FTS 저장 실패를 만든다.
        raw.execute_batch("DROP TABLE messages_fts;").unwrap();
        drop(raw);

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let idx = SqliteIndexer::new(
            store,
            Box::new(|t: &str| t.to_string()),
            Some(Box::new(CountingEmbedder(calls.clone()))),
        );
        let ss = StoredSession {
            messages: vec![msg(1, None, "검색 시스템")],
            head: Some(1),
        };
        idx.persist("s1", &ss.into());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "FTS 저장 실패 시 벡터 색인을 중단해야 함"
        );
        let _ = std::fs::remove_file(&path);
    }
}
