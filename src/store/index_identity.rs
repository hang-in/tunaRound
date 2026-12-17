// 검색 인덱스 정체성(토크나이저·FTS 형식·임베딩)을 DB config에 기록하고 불일치를 경고한다.

use crate::store::sqlite::SqliteStore;

const KEY_TOKENIZER_BACKEND: &str = "search.tokenizer_backend";
const KEY_FTS_FORMAT_VERSION: &str = "search.fts_format_version";
const KEY_EMBEDDING_MODEL: &str = "search.embedding_model";
const KEY_EMBEDDING_ENDPOINT: &str = "search.embedding_endpoint";
const KEY_EMBEDDING_DIM: &str = "search.embedding_dim";

/// 현재 프로세스가 색인·질의에 쓰는 검색 인덱스 정체성이다.
/// DB config KV에 기록된 값과 대조해, 백엔드가 바뀐 채 색인과 질의가 어긋나는
/// 상황을 조용한 품질 저하가 아니라 경고와 재색인 유도로 표면화한다.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexIdentity {
    tokenizer_backend: Option<String>,
    fts_format_version: Option<String>,
    embedding_model: Option<String>,
    embedding_endpoint: Option<String>,
    embedding_dim: Option<usize>,
}

impl IndexIdentity {
    /// 토크나이저 백엔드 이름(kiwi·lindera·simple)으로 정체성을 만든다.
    /// FTS 형식 버전은 현재 코드의 색인 레이아웃 버전으로 함께 기록한다.
    pub fn for_tokenizer(backend: &str) -> Self {
        Self {
            tokenizer_backend: Some(backend.to_string()),
            fts_format_version: Some(crate::search::FTS_FORMAT_VERSION.to_string()),
            ..Self::default()
        }
    }

    /// 임베더의 모델·엔드포인트·차원을 정체성에 반영한다.
    /// 차원은 임베더가 아직 모르면(0) 기록하지 않는다. 첫 임베딩 뒤 다시 호출하면 채워진다.
    pub fn with_embedder(
        mut self,
        embedder: Option<&dyn crate::store::embedding::Embedder>,
    ) -> Self {
        if let Some(emb) = embedder {
            self.embedding_model = Some(emb.model_id());
            self.embedding_endpoint = emb.endpoint();
            let dim = emb.dim();
            self.embedding_dim = if dim > 0 { Some(dim) } else { None };
        }
        self
    }

    /// DB 기록과 대조하고, 비어 있는 기록은 현재 값으로 채운다. 경고 문구 목록을 반환한다.
    /// 불일치하면 기록을 덮지 않는다. 재색인(reindex)이 끝난 뒤 force=true로 호출해야
    /// 새 정체성이 기록되고 경고가 사라진다. 정체성 기록이 없는 기존 인덱스도 같은
    /// 이유로 기록하지 않고 경고만 남긴다(어떤 백엔드로 만든 색인인지 알 수 없으므로).
    pub fn check_and_record(
        &self,
        store: &SqliteStore,
        force: bool,
    ) -> Result<Vec<String>, String> {
        let (_, _, fts_count, vector_count, _) = store.index_stats()?;
        let mut warnings = Vec::new();
        let mut unrecorded: Vec<&str> = Vec::new();

        // 토크나이저 그룹. 백엔드가 대표 키이고 FTS 형식 버전은 보조 키다.
        let backend_stored = store.get_config(KEY_TOKENIZER_BACKEND)?;
        self.check_field(
            store,
            KEY_TOKENIZER_BACKEND,
            "토크나이저 백엔드",
            self.tokenizer_backend.as_deref(),
            force || fts_count == 0,
            force,
            &mut warnings,
            &mut unrecorded,
        )?;
        let backend_matches = backend_stored.is_some()
            && backend_stored.as_deref() == self.tokenizer_backend.as_deref();
        self.check_field(
            store,
            KEY_FTS_FORMAT_VERSION,
            "FTS 형식 버전",
            self.fts_format_version.as_deref(),
            force || fts_count == 0 || backend_matches,
            force,
            &mut warnings,
            &mut unrecorded,
        )?;

        // 임베딩 그룹. 모델이 대표 키이고 엔드포인트·차원은 보조 키다.
        let model_stored = store.get_config(KEY_EMBEDDING_MODEL)?;
        self.check_field(
            store,
            KEY_EMBEDDING_MODEL,
            "임베딩 모델",
            self.embedding_model.as_deref(),
            force || vector_count == 0,
            force,
            &mut warnings,
            &mut unrecorded,
        )?;
        let model_matches =
            model_stored.is_some() && model_stored.as_deref() == self.embedding_model.as_deref();
        let secondary_allowed = force || vector_count == 0 || model_matches;
        self.check_field(
            store,
            KEY_EMBEDDING_ENDPOINT,
            "임베딩 엔드포인트",
            self.embedding_endpoint.as_deref(),
            secondary_allowed,
            force,
            &mut warnings,
            &mut unrecorded,
        )?;
        let dim = self.embedding_dim.map(|d| d.to_string());
        self.check_field(
            store,
            KEY_EMBEDDING_DIM,
            "임베딩 차원",
            dim.as_deref(),
            secondary_allowed,
            force,
            &mut warnings,
            &mut unrecorded,
        )?;

        if !unrecorded.is_empty() {
            warnings.push(format!(
                "검색 인덱스 정체성이 기록되지 않은 기존 DB입니다({}). 어떤 백엔드로 만든 색인인지 \
                 확인할 수 없으니 `tunaround reindex --db <경로>`로 재색인해 정체성을 기록하세요.",
                unrecorded.join(", ")
            ));
        }
        Ok(warnings)
    }

    /// 한 필드를 대조한다. allow_record가 거짓인 미기록 필드는 기록하지 않고
    /// unrecorded 목록에 올려 호출자가 한 번에 경고하게 한다.
    #[allow(clippy::too_many_arguments)]
    fn check_field(
        &self,
        store: &SqliteStore,
        key: &str,
        label: &'static str,
        current: Option<&str>,
        allow_record: bool,
        force: bool,
        warnings: &mut Vec<String>,
        unrecorded: &mut Vec<&'static str>,
    ) -> Result<(), String> {
        let Some(current) = current else {
            return Ok(());
        };
        match store.get_config(key)? {
            Some(stored) if stored == current => Ok(()),
            Some(stored) => {
                if force {
                    store.set_config(key, current)
                } else {
                    warnings.push(format!(
                        "검색 인덱스 정체성 불일치: {label} 기록={stored} 현재={current}. \
                         색인과 질의가 어긋나 검색 품질이 떨어질 수 있습니다. \
                         `tunaround reindex --db <경로>`로 재색인하세요."
                    ));
                    Ok(())
                }
            }
            None => {
                if allow_record {
                    store.set_config(key, current)
                } else {
                    unrecorded.push(label);
                    Ok(())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{StoredMessage, StoredSession};

    fn session() -> StoredSession {
        StoredSession {
            messages: vec![StoredMessage {
                id: 1,
                parent_id: None,
                speaker: "a".into(),
                content: "검색 시스템".into(),
            }],
            head: Some(1),
        }
    }

    #[test]
    fn records_on_empty_db_and_warns_on_backend_change() {
        let db = SqliteStore::open_memory().unwrap();
        let kiwi = IndexIdentity::for_tokenizer("kiwi");
        assert!(kiwi.check_and_record(&db, false).unwrap().is_empty());
        assert_eq!(
            db.get_config(KEY_TOKENIZER_BACKEND).unwrap().as_deref(),
            Some("kiwi")
        );
        assert_eq!(
            db.get_config(KEY_FTS_FORMAT_VERSION).unwrap().as_deref(),
            Some(crate::search::FTS_FORMAT_VERSION)
        );

        // 백엔드가 바뀌면 경고하고 기록은 덮지 않는다.
        let lindera = IndexIdentity::for_tokenizer("lindera");
        let warnings = lindera.check_and_record(&db, false).unwrap();
        assert_eq!(warnings.len(), 1, "백엔드 불일치 경고 1건: {warnings:?}");
        assert!(warnings[0].contains("reindex"), "재색인 유도 문구 포함");
        assert_eq!(
            db.get_config(KEY_TOKENIZER_BACKEND).unwrap().as_deref(),
            Some("kiwi"),
            "불일치 시 기록을 덮지 않음"
        );

        // 재색인 완료 후 force로 기록하면 경고가 사라진다.
        assert!(lindera.check_and_record(&db, true).unwrap().is_empty());
        assert!(lindera.check_and_record(&db, false).unwrap().is_empty());
        assert_eq!(
            db.get_config(KEY_TOKENIZER_BACKEND).unwrap().as_deref(),
            Some("lindera")
        );
    }

    #[test]
    fn unrecorded_existing_index_warns_until_reindex() {
        // 정체성 기록이 생기기 전 DB: 색인은 있는데 기록이 없으면 현재 백엔드로
        // 만든 색인이라고 단정할 수 없으므로 기록하지 않고 경고한다.
        let db = SqliteStore::open_memory().unwrap();
        db.save_session("s", &session(), |t| t.to_string()).unwrap();
        let identity = IndexIdentity::for_tokenizer("lindera");
        let warnings = identity.check_and_record(&db, false).unwrap();
        assert_eq!(
            warnings.len(),
            1,
            "미기록 경고 1건으로 합쳐짐: {warnings:?}"
        );
        assert!(warnings[0].contains("reindex"));
        assert_eq!(db.get_config(KEY_TOKENIZER_BACKEND).unwrap(), None);

        // 재색인 후 force 기록하면 이후 경고가 없다.
        assert!(identity.check_and_record(&db, true).unwrap().is_empty());
        assert!(identity.check_and_record(&db, false).unwrap().is_empty());
    }

    #[test]
    fn embedding_identity_records_model_and_dim() {
        let db = SqliteStore::open_memory().unwrap();
        let mock = crate::store::embedding::MockEmbedder::new(64);
        let identity = IndexIdentity::for_tokenizer("simple").with_embedder(Some(&mock));
        assert!(identity.check_and_record(&db, false).unwrap().is_empty());
        assert_eq!(
            db.get_config(KEY_EMBEDDING_MODEL).unwrap().as_deref(),
            Some("mock-64")
        );
        assert_eq!(
            db.get_config(KEY_EMBEDDING_DIM).unwrap().as_deref(),
            Some("64")
        );

        // 모델이 바뀌면 경고한다.
        let other = crate::store::embedding::MockEmbedder::new(32);
        let changed = IndexIdentity::for_tokenizer("simple").with_embedder(Some(&other));
        let warnings = changed.check_and_record(&db, false).unwrap();
        assert!(
            warnings.iter().any(|w| w.contains("임베딩 모델")),
            "모델 불일치 경고: {warnings:?}"
        );
    }
}
