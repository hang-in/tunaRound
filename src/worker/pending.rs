// complete 보고의 로컬 영속: 러너 결과를 보고 전에 파일로 남겨, 보고 실패·워커 재기동
// 시에도 결과를 잃지 않고 재보고한다(결과 유실로 인한 재실행·부수효과 이중 적용 방지).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 영속할 complete 보고 한 건. task_id가 파일명이 된다(hex32 전제, 워커 파싱이 강제).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingReport {
    pub task_id: String,
    pub agent: String,
    pub claim_generation: Option<i64>,
    pub result: String,
}

/// pending 보고 디렉토리. TUNAROUND_PENDING_DIR가 있으면 그곳(테스트·운영 오버라이드),
/// 없으면 ~/.tunaround/pending-reports. HOME을 못 찾으면 None(영속 생략, 로그 대상).
pub fn pending_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("TUNAROUND_PENDING_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()?;
    Some(
        PathBuf::from(home)
            .join(".tunaround")
            .join("pending-reports"),
    )
}

fn report_path(dir: &Path, task_id: &str) -> PathBuf {
    dir.join(format!("{task_id}.json"))
}

/// 보고를 원자적으로 저장한다(tmp 파일 + rename). 결과 본문이 담기므로 unix에서는
/// 0600으로 만든다. 같은 task의 재저장은 덮어쓴다(최신 결과가 정본).
pub fn save_pending(dir: &Path, report: &PendingReport) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("pending 디렉토리 생성 실패: {e}"))?;
    let path = report_path(dir, &report.task_id);
    let tmp = dir.join(format!(".{}.json.tmp", report.task_id));
    let body = serde_json::to_string(report).map_err(|e| format!("pending 직렬화 실패: {e}"))?;
    std::fs::write(&tmp, body).map_err(|e| format!("pending 쓰기 실패: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path).map_err(|e| format!("pending rename 실패: {e}"))?;
    Ok(path)
}

/// 디렉토리의 pending 보고를 전부 읽는다. 디렉토리가 없으면 빈 목록(정상).
/// 깨진 파일은 건너뛰고 로그를 남긴다(하나의 손상이 나머지의 재보고를 막지 않게).
pub fn load_pending(dir: &Path) -> Vec<PendingReport> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|body| {
                serde_json::from_str::<PendingReport>(&body).map_err(|e| e.to_string())
            }) {
            Ok(report) => out.push(report),
            Err(e) => eprintln!(
                "[work] pending 보고 파일 읽기 실패(건너뜀) {}: {e}",
                path.display()
            ),
        }
    }
    out.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    out
}

/// 보고가 확정적으로 끝났을 때(성공 또는 전이 불가) 파일을 지운다. 없으면 무시.
pub fn remove_pending(dir: &Path, task_id: &str) {
    let _ = std::fs::remove_file(report_path(dir, task_id));
}

/// complete 에러가 확정적 종료인지 판정한다(순수 함수). 서버가 전이 불가로 거부하면
/// task가 이미 terminal이거나 다른 실행이 소유하므로 재보고해도 소용없어 파일을 지운다.
/// 네트워크 등 일시 오류는 false라 파일을 남겨 다음 패스에 재보고한다.
pub fn is_definitive_report_error(err: &str) -> bool {
    err.contains("전이 불가") || err.contains("task 없음")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tuna-pending-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn pending_report_roundtrip_and_remove() {
        let dir = temp_dir("roundtrip");
        let report = PendingReport {
            task_id: "a".repeat(32),
            agent: "worker-a".into(),
            claim_generation: Some(2),
            result: "결과 본문".into(),
        };
        save_pending(&dir, &report).unwrap();
        let loaded = load_pending(&dir);
        assert_eq!(loaded, vec![report.clone()]);
        remove_pending(&dir, &report.task_id);
        assert!(load_pending(&dir).is_empty(), "삭제 후 빈 목록");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_pending_missing_dir_is_empty_and_broken_file_skipped() {
        let dir = temp_dir("broken");
        assert!(load_pending(&dir).is_empty(), "없는 디렉토리는 빈 목록");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("broken.json"), "{not json").unwrap();
        let report = PendingReport {
            task_id: "b".repeat(32),
            agent: "worker-a".into(),
            claim_generation: None,
            result: "ok".into(),
        };
        save_pending(&dir, &report).unwrap();
        assert_eq!(load_pending(&dir), vec![report], "깨진 파일만 건너뜀");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn definitive_report_error_classification() {
        assert!(is_definitive_report_error(
            "완료 처리 실패: 전이 불가: task_id=x (현재 state=canceled, working만 complete 가능)"
        ));
        assert!(is_definitive_report_error(
            "완료 처리 실패: task 없음: task_id=x"
        ));
        assert!(!is_definitive_report_error(
            "tools/call(complete_task) 요청 실패: connection refused"
        ));
    }
}
