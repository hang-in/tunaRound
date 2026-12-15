// 에이전트 자식 프로세스를 idle watchdog와 함께 구동하고 stdout를 수집하는 공유 실행 헬퍼.

use super::RunError;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

/// 러너 총 실행시간 기본 상한. 근거: 워커 lease 연장 상한이 36회 x 5분 = 3시간
/// (worker/run_loop.rs MAX_LEASE_EXTENSIONS)이라, 그보다 오래 도는 러너는 어차피 lease를
/// 잃고 requeue 대상이 된다. 총 상한을 같은 3시간으로 맞춰 "주기적으로 출력만 하면 영원히
/// 도는" 러너를 lease 예산 안에서 끊는다(idle 600초와 별개 축).
pub(crate) const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(3 * 60 * 60);

/// stdout 누적 기본 상한(바이트). stream-json/JSONL 한 턴 출력은 통상 수백 KB 이하이고
/// 토론 발언 상한은 4000자다. 8MiB는 장기 코딩 턴의 도구 이벤트까지 넉넉히 수용하면서
/// 폭주 출력이 워커 메모리를 무한히 먹는 것을 막는 값이다. 초과 시 절단이 아니라 kill+에러다
/// (잘린 stream-json은 result 라인을 잃어 부분 성공으로 위장될 수 있기 때문).
pub(crate) const DEFAULT_MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;

/// stderr 보관 상한(바이트). stderr는 실패 사유 표시용이라 앞부분이면 충분하다. 초과분은
/// 버리되 배수는 계속해 pipe 역압 데드락을 막는다.
const MAX_STDERR_BYTES: usize = 256 * 1024;

/// 자식 프로세스에 부모 환경에서 물려줄 변수 allowlist. env_clear 후 이 목록만 복사한다.
/// TUNA_BROKER_TOKEN 등 브로커 비밀과 무관한 자격증명은 차단하고, 실행에 필요한
/// PATH/HOME/로케일/임시디렉토리와 에이전트 자신의 설정 위치·제공자 키만 남긴다.
/// 제공자 키(ANTHROPIC_API_KEY 등)는 에이전트 본인이 API 호출에 쓰는 자격증명이라
/// 차단하면 키 인증 구성이 깨진다. 프록시 변수(HTTP_PROXY 등)는 자격증명을 품을 수 있어
/// 의도적으로 제외한다(필요해지면 명시 주입 경로로 다룬다).
const ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "TZ",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CODEX_HOME",
    "CLAUDE_CONFIG_DIR",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    // Windows 실행에 필요한 시스템 변수.
    "SystemRoot",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    // Windows 시스템/셸이 참조하는 나머지 표준 변수(node/npm 셰임·에이전트 CLI 포함).
    "SystemDrive",
    "HOMEDRIVE",
    "HOMEPATH",
    "USERNAME",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "ProgramData",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "ALLUSERSPROFILE",
    "PUBLIC",
    "OS",
    "PSModulePath",
    "PROCESSOR_ARCHITEW6432",
];

/// 부모 환경 목록에서 allowlist에 든 변수만 골라낸다(순수 함수, 테스트 대상).
/// Windows 환경변수 이름은 대소문자 무구분이고 실제 표기는 Path/ComSpec/windir처럼
/// 네이티브 케이싱이라, 정확 매칭이면 자식이 PATH를 잃는다. 대소문자 무시로 비교한다
/// (Unix에서 소문자 path까지 허용되지만, 부모가 그 이름을 쓴 경우의 의도된 상속이다).
fn is_allowed_env(key: &str) -> bool {
    ENV_ALLOWLIST
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(key))
}

#[cfg(test)]
fn filter_env<I>(vars: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    vars.into_iter()
        .filter(|(k, _)| is_allowed_env(k))
        .collect()
}

/// 한 자식 프로세스 실행 명세. argv·stdin·작업디렉토리·타임아웃·상한·로그 라벨.
pub(crate) struct ExecSpec {
    pub bin: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub stdin: Option<String>,
    pub idle_timeout: Duration,
    /// 총 실행시간 상한(출력 유무 무관). 초과 시 프로세스 그룹 kill + Timeout.
    pub total_timeout: Duration,
    /// stdout 누적 바이트 상한. 초과 시 프로세스 그룹 kill + Io 에러.
    pub max_stdout_bytes: usize,
    /// 외부 취소 신호(워커가 lease 상실·task 취소를 감지하면 세운다). 세워지면 watchdog가
    /// 프로세스 그룹을 kill하고 Canceled를 반환한다.
    pub cancel: Option<Arc<AtomicBool>>,
    pub label: String,
    /// 자식에 추가로 주입할 환경변수(key, value). 부모 환경은 env_clear + allowlist만
    /// 상속하므로, 비밀은 이 경로로만 명시 주입한다(codex/claude bearer 토큰 등).
    pub env: Vec<(String, String)>,
}

impl Default for ExecSpec {
    fn default() -> Self {
        Self {
            bin: String::new(),
            args: Vec::new(),
            cwd: None,
            stdin: None,
            idle_timeout: Duration::from_secs(600),
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
            cancel: None,
            label: String::new(),
            env: Vec::new(),
        }
    }
}

/// watchdog에 함수 scope 종료를 알려 trailing-kill race(이미 reap된 PID에 kill 송출)를 막는 RAII 가드.
struct WatchdogGuard(Arc<AtomicBool>);
impl Drop for WatchdogGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Windows에서 확장자 없는 bin을 PATH 디렉토리들에서 .exe/.cmd/.bat/.com 순으로 찾아 풀경로 반환.
/// 이미 확장자/경로가 있거나 못 찾으면 None(원본 유지). 순수 함수(테스트용).
#[cfg(windows)]
fn resolve_bin_in(bin: &str, dirs: &[std::path::PathBuf]) -> Option<String> {
    use std::path::Path;
    if bin.contains('/') || bin.contains('\\') || Path::new(bin).extension().is_some() {
        return None;
    }
    const EXTS: [&str; 4] = ["exe", "cmd", "bat", "com"];
    for dir in dirs {
        for ext in EXTS {
            let cand = dir.join(format!("{bin}.{ext}"));
            if cand.is_file() {
                return cand.to_str().map(|s| s.to_string());
            }
        }
    }
    None
}

/// spawn용 bin 해석. Windows에서 PATH를 뒤져 풀경로화(.cmd 래핑 가능케). 그 외/실패 시 원본.
fn resolve_bin(bin: &str) -> String {
    #[cfg(windows)]
    {
        if let Ok(path) = std::env::var("PATH") {
            let dirs: Vec<std::path::PathBuf> = std::env::split_paths(&path).collect();
            if let Some(found) = resolve_bin_in(bin, &dirs) {
                return found;
            }
        }
        bin.to_string()
    }
    #[cfg(not(windows))]
    {
        bin.to_string()
    }
}

/// watchdog가 자식을 강제 종료한 사유. 0=없음, 1=idle, 2=총시간, 3=외부 취소.
const KILL_NONE: u8 = 0;
const KILL_IDLE: u8 = 1;
const KILL_TOTAL: u8 = 2;
const KILL_CANCEL: u8 = 3;

/// 자식을 spawn해 watchdog로 감시하며 stdout를 수집한다.
/// 무출력 idle_timeout 초과, 총 실행시간 total_timeout 초과, 외부 취소 신호 중 먼저 닿는
/// 조건에서 프로세스 그룹 전체를 kill한다. stdout 누적은 max_stdout_bytes를 넘으면 kill하고
/// 에러를 반환한다. 자식 환경은 env_clear + allowlist + 명시 주입(spec.env)만으로 구성한다.
pub(crate) fn run_with_watchdog(spec: &ExecSpec) -> Result<String, RunError> {
    let mut cmd = Command::new(resolve_bin(&spec.bin));
    cmd.args(&spec.args);
    // 부모 환경 전체 상속을 끊는다: 브로커 토큰 등 비밀이 에이전트 자식까지 내려가지 않게
    // allowlist만 복사하고, 필요한 비밀은 spec.env로 명시 주입한 것만 더한다.
    cmd.env_clear();
    // vars()는 비-UTF8 환경변수가 하나라도 있으면 패닉한다(Windows UTF-16 환경에서 가능).
    // vars_os로 읽어 이름이 UTF-8인 allowlist 변수만 값은 OsString 그대로 복사한다.
    for (k, v) in std::env::vars_os() {
        if let Some(key) = k.to_str()
            && is_allowed_env(key)
        {
            cmd.env(k, v);
        }
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    if let Some(dir) = &spec.cwd {
        cmd.current_dir(dir);
    }
    if spec.stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    // Unix에서는 CLI와 그 후손만 묶인 별도 process group을 만든다.
    // process_group(0)은 spawn된 자식의 PID를 PGID로 사용하므로 watchdog가 그룹 전체를 종료할 수 있다.
    #[cfg(unix)]
    cmd.process_group(0);

    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| RunError::Spawn(format!("{} spawn 실패 ({}): {e}", spec.label, spec.bin)))?;

    // 프롬프트 stdin 주입(별 스레드 - 큰 입력 pipe 데드락 회피). 쓰기 결과는 버리지 않고 핸들로
    // 보관했다가 자식 종료 후 join해 회수한다(#138 A-2: write_all 실패가 성공/idle timeout으로
    // 위장되던 침묵 제거). 자식이 stdout를 쏟는 동안 이쪽은 pipe 역압으로 블록될 수 있어 선-join은
    // 데드락이다 - join은 반드시 child.wait() 뒤.
    let stdin_handle = if let Some(input) = &spec.stdin
        && let Some(mut stdin) = child.stdin.take()
    {
        let bytes = input.clone().into_bytes();
        Some(std::thread::spawn(move || stdin.write_all(&bytes)))
    } else {
        None
    };

    // stderr 동시 배수(pipe-buffer 데드락 회피). 보관은 MAX_STDERR_BYTES까지만 하고
    // 초과분은 버리면서 배수를 계속한다(폭주 stderr가 메모리를 먹지 않게).
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut kept: Vec<u8> = Vec::new();
            let mut truncated = false;
            let mut buf = [0u8; 8192];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = MAX_STDERR_BYTES.saturating_sub(kept.len());
                        if room >= n {
                            kept.extend_from_slice(&buf[..n]);
                        } else {
                            kept.extend_from_slice(&buf[..room]);
                            truncated = true;
                        }
                    }
                    Err(_) => break,
                }
            }
            let mut s = String::from_utf8_lossy(&kept).into_owned();
            if truncated {
                s.push_str("\n[stderr 상한 초과로 절단됨]");
            }
            s
        })
    });

    // watchdog: idle(무출력)·총시간·외부 취소를 한 폴링 스레드가 본다.
    let last_activity = Arc::new(Mutex::new(Instant::now()));
    let kill_reason = Arc::new(AtomicU8::new(KILL_NONE));
    let watchdog_done = Arc::new(AtomicBool::new(false));
    let pid = child.id();
    let idle_timeout = spec.idle_timeout;
    let total_timeout = spec.total_timeout;
    let cancel = spec.cancel.clone();
    let tick = poll_interval(idle_timeout.min(total_timeout));
    {
        let last_act = Arc::clone(&last_activity);
        let reason_w = Arc::clone(&kill_reason);
        let done = Arc::clone(&watchdog_done);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(tick);
                if done.load(Ordering::SeqCst) {
                    return;
                }
                let reason = if cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                    KILL_CANCEL
                } else if started.elapsed() > total_timeout {
                    KILL_TOTAL
                } else if last_act.lock().map(|g| g.elapsed()).unwrap_or_default() > idle_timeout {
                    KILL_IDLE
                } else {
                    KILL_NONE
                };
                if reason != KILL_NONE {
                    reason_w.store(reason, Ordering::SeqCst);
                    kill_pid(pid);
                    return;
                }
            }
        });
    }
    let _guard = WatchdogGuard(Arc::clone(&watchdog_done));

    // stdout 청크 단위 읽기. 매 청크마다 활동 타이머를 리셋하고, 누적 상한을 넘으면
    // 프로세스 그룹을 kill한 뒤 에러로 분류한다(절단본을 성공으로 위장하지 않음).
    let mut collected: Vec<u8> = Vec::new();
    let mut stdout_err: Option<RunError> = None;
    if let Some(mut pipe) = child.stdout.take() {
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Ok(mut g) = last_activity.lock() {
                        *g = Instant::now();
                    }
                    if collected.len() + n > spec.max_stdout_bytes {
                        stdout_err = Some(RunError::Io(format!(
                            "{} stdout 누적 상한 {}바이트 초과로 종료했습니다.",
                            spec.label, spec.max_stdout_bytes
                        )));
                        break;
                    }
                    collected.extend_from_slice(&buf[..n]);
                }
                Err(e) => {
                    stdout_err = Some(RunError::Io(format!(
                        "{} stdout 읽기 실패: {e}",
                        spec.label
                    )));
                    break;
                }
            }
        }
    }
    // 읽기 에러·상한 초과로 조기 이탈하는 경로: 자식을 kill/wait 없이 방치하면
    // WatchdogGuard가 done=true로 무장해제되어 watchdog도 더 이상 안 죽인다.
    // 타임아웃 경로와 동일하게 트리를 정리한 뒤 에러를 반환한다.
    if let Some(err) = stdout_err {
        kill_pid(pid);
        let _ = child.wait();
        return Err(err);
    }

    let stderr = stderr_handle
        .map(|h| h.join().unwrap_or_default())
        .unwrap_or_default();

    let status = child
        .wait()
        .map_err(|e| RunError::Io(format!("{} wait 실패: {e}", spec.label)))?;

    // stdin 쓰기 결과 회수(#138 A-2). 자식이 이미 종료해 파이프가 닫혔으므로 join은 곧 돌아온다.
    // 스레드 패닉도 쓰기 실패로 취급한다(결과 유실을 성공으로 위장하지 않음).
    let stdin_result = match stdin_handle {
        Some(h) => h
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("stdin 쓰기 스레드 패닉"))),
        None => Ok(()),
    };

    // watchdog 종료 사유를 종료 코드 검사보다 먼저 본다(kill된 자식은 비정상 종료라
    // Spawn으로 오분류될 수 있음. 이때 쓰기 실패는 kill의 부수 결과라 근본 원인이 이긴다).
    match kill_reason.load(Ordering::SeqCst) {
        KILL_CANCEL => {
            return Err(RunError::Canceled(format!(
                "{} 실행이 외부 취소 신호로 종료됐습니다(lease 상실 또는 task 취소).",
                spec.label
            )));
        }
        KILL_TOTAL => {
            return Err(RunError::Timeout(format!(
                "{} 총 실행시간 상한 {}s 초과로 watchdog가 종료했습니다.",
                spec.label,
                total_timeout.as_secs()
            )));
        }
        KILL_IDLE => {
            return Err(RunError::Timeout(format!(
                "{} 타임아웃: {}s 무출력으로 watchdog가 종료했습니다.",
                spec.label,
                idle_timeout.as_secs()
            )));
        }
        _ => {}
    }
    if !status.success() {
        // 쓰기 실패 + 자식 비정상 종료 = 입력이 통째/부분 유실된 실행(#138 A-2). exit 코드보다
        // 근본 원인에 가까우므로 Io로 재분류하고, 남았을 수 있는 손자까지 트리를 정리한다.
        // 트리 정리는 Unix 한정(gemini HIGH): 여기는 wait() 후 = PID가 이미 회수된 유일한 kill
        // 지점이라, Windows taskkill /PID는 무의미(루트 사망 = 손자 열거 불가)하고 재사용된 PID를
        // 오살할 수 있다. Unix는 pgid가 살아있는 동안 PID 재사용이 금지라 그룹 kill이 안전·유효하다.
        if let Err(e) = &stdin_result {
            #[cfg(unix)]
            kill_pid(pid);
            return Err(RunError::Io(format!(
                "{} stdin 주입 실패({e}) 후 자식 비정상 종료(exit {:?}): {}",
                spec.label,
                status.code(),
                stderr.trim()
            )));
        }
        let detail = if stderr.trim().is_empty() {
            format!("exit {:?}", status.code())
        } else {
            stderr.trim().to_string()
        };
        return Err(RunError::Spawn(format!("{} 실패: {detail}", spec.label)));
    }
    // 자식이 stdin을 다 읽지 않고 정상 종료(exit 0 + 유효 출력)하는 러너의 파이프 파손(EPIPE류)은
    // 실패가 아니다(#138 A-2 뉘앙스) - 성공 경로에서는 쓰기 실패를 무시한다.
    // 비-UTF-8 stdout은 기존 lines() 경로와 동일하게 Io 에러로 분류한다.
    String::from_utf8(collected)
        .map_err(|e| RunError::Io(format!("{} stdout이 UTF-8이 아닙니다: {e}", spec.label)))
}

/// watchdog 폴링 간격. 짧은 타임아웃(테스트)에도 제때 발화하도록 비례하되, 외부 취소 신호
/// 반응성이 30초까지 늦지 않도록 상한을 1초로 둔다(폴링 스레드 1개의 초당 1회 기상은 무시 가능).
fn poll_interval(timeout: Duration) -> Duration {
    (timeout / 5).clamp(Duration::from_millis(20), Duration::from_secs(1))
}

/// 자식 PID를 루트로 하는 프로세스 트리를 best-effort로 강제 종료한다.
/// worker.rs::run_on_task의 타임아웃 kill도 이 함수를 재사용한다(직계 자식만 죽이면 손자 프로세스가
/// 고아로 남는 문제를 여기서 이미 해결했으므로).
pub(crate) fn kill_pid(pid: u32) {
    #[cfg(unix)]
    {
        // run_with_watchdog가 process_group(0)으로 자식 PID를 PGID로 만들었으므로,
        // 음수 PID(그룹 전체)에 SIGKILL을 syscall로 직접 보낸다. 외부 `kill -9 -PID`는
        // util-linux 등에서 음수 인자가 옵션으로 파싱돼 그룹을 못 죽이는 이식성 함정이 있다.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .status();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 주어진 bin·argv로 ExecSpec을 만든다(테스트 공용 빌더).
    fn spec_from(bin: &str, args: &[&str], idle_ms: u64) -> ExecSpec {
        ExecSpec {
            bin: bin.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            cwd: None,
            stdin: None,
            idle_timeout: Duration::from_millis(idle_ms),
            label: "test".into(),
            ..Default::default()
        }
    }

    // 아래 세 시나리오 헬퍼는 OS 인지형이다. sh 는 clean Windows에 없으므로,
    // 같은 watchdog 거동(무출력 idle / 즉시 출력 / 비정상 종료)을 Unix=sh -c, Windows=cmd /C 로 각각 재현한다.

    /// 무출력으로 수 초 도는 자식(idle 타임아웃 발화 검증용). Windows는 ping의 무출력 대기로 등가 재현.
    fn spec_idle_no_output(idle_ms: u64) -> ExecSpec {
        #[cfg(not(windows))]
        let (bin, args): (&str, &[&str]) = ("sh", &["-c", "exec sleep 5"]);
        // ping -n 6 = 약 5초 대기, 출력은 nul로 버려 stdout 무출력을 보장한다.
        #[cfg(windows)]
        let (bin, args): (&str, &[&str]) = ("cmd", &["/C", "ping -n 6 127.0.0.1 >nul"]);
        spec_from(bin, args, idle_ms)
    }

    /// 즉시 두 줄 출력 후 정상 종료(출력이 타이머를 리셋해 오탐 타임아웃이 없음을 검증).
    fn spec_two_lines(idle_ms: u64) -> ExecSpec {
        #[cfg(not(windows))]
        let (bin, args): (&str, &[&str]) = ("sh", &["-c", "printf 'line1\\nline2\\n'"]);
        #[cfg(windows)]
        let (bin, args): (&str, &[&str]) = ("cmd", &["/C", "echo line1&echo line2"]);
        spec_from(bin, args, idle_ms)
    }

    /// 무출력으로 즉시 비정상 종료(Timeout 아닌 Spawn 오류로 분류되는지 검증).
    fn spec_nonzero_exit(idle_ms: u64) -> ExecSpec {
        #[cfg(not(windows))]
        let (bin, args): (&str, &[&str]) = ("sh", &["-c", "exit 3"]);
        #[cfg(windows)]
        let (bin, args): (&str, &[&str]) = ("cmd", &["/C", "exit 3"]);
        spec_from(bin, args, idle_ms)
    }

    #[test]
    fn idle_no_output_triggers_timeout() {
        let out = run_with_watchdog(&spec_idle_no_output(150));
        match out {
            Err(RunError::Timeout(_)) => {}
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    #[test]
    fn output_then_exit_succeeds_no_false_timeout() {
        // 즉시 출력 후 종료 -> 타이머 리셋되어 타임아웃 없이 stdout 수집.
        let out = run_with_watchdog(&spec_two_lines(2000)).expect("ok");
        assert!(out.contains("line1"));
        assert!(out.contains("line2"));
    }

    #[test]
    fn nonzero_exit_is_spawn_error_not_timeout() {
        // 무출력이지만 즉시 비정상 종료 -> Timeout 아님(Spawn).
        let out = run_with_watchdog(&spec_nonzero_exit(2000));
        assert!(matches!(out, Err(RunError::Spawn(_))));
    }

    // --- #138 A-2: stdin 쓰기 실패 가시화 ---

    /// pipe 버퍼(수 KB~64KB)보다 확실히 큰 stdin. write_all이 자식 종료 시점까지 블록되다
    /// 파이프 파손 에러를 받게 만든다(작은 입력은 버퍼에 다 들어가 실패가 재현되지 않음).
    fn big_stdin() -> String {
        "x".repeat(1_000_000)
    }

    #[test]
    fn stdin_write_failure_with_abnormal_exit_is_io_error() {
        // 큰 stdin을 읽지 않고 즉시 비정상 종료 -> 쓰기 실패가 exit 코드(Spawn)로 위장되지 않고
        // 근본 원인인 Io(stdin 주입 실패)로 재분류되어야 한다.
        let mut spec = spec_nonzero_exit(5_000);
        spec.stdin = Some(big_stdin());
        match run_with_watchdog(&spec) {
            Err(RunError::Io(msg)) => assert!(
                msg.contains("stdin"),
                "에러 메시지에 stdin 주입 실패가 드러나야 함: {msg}"
            ),
            other => panic!("Io 재분류여야 함: {other:?}"),
        }
    }

    #[test]
    fn stdin_unread_with_success_exit_is_benign() {
        // EPIPE 뉘앙스: stdin을 다 읽지 않고 정상 종료(exit 0 + 유효 출력)하는 러너를 실패로
        // 오탐하면 안 된다(성공 경로에서 쓰기 실패는 무시).
        let mut spec = spec_two_lines(5_000);
        spec.stdin = Some(big_stdin());
        let out = run_with_watchdog(&spec).expect("정상 종료는 stdin 미소비여도 성공이어야 함");
        assert!(out.contains("line1"));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_spawned_process_tree() {
        let pid_file = std::env::temp_dir().join(format!(
            "tunaround-process-tree-{}-{}.pid",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let command = format!(
            "sleep 30 & child=$!; printf '%s' \"$child\" > '{}'; wait \"$child\"",
            pid_file.display()
        );

        let started = Instant::now();
        let out = run_with_watchdog(&spec_from("sh", &["-c", &command], 200));
        assert!(matches!(out, Err(RunError::Timeout(_))));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "process tree was not terminated promptly"
        );

        let child_pid = std::fs::read_to_string(&pid_file)
            .expect("spawned child pid file")
            .trim()
            .to_string();
        let _ = std::fs::remove_file(&pid_file);

        let mut still_alive = true;
        for _ in 0..20 {
            still_alive = Command::new("kill")
                .args(["-0", &child_pid])
                .status()
                .is_ok_and(|status| status.success());
            if !still_alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!still_alive, "spawned child {child_pid} survived timeout");
    }

    #[test]
    fn env_filter_drops_broker_secret_keeps_path_home() {
        let vars = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("HOME".to_string(), "/home/x".to_string()),
            ("TUNA_BROKER_TOKEN".to_string(), "secret".to_string()),
            ("TUNAROUND_TOKEN".to_string(), "secret2".to_string()),
            ("AWS_SECRET_ACCESS_KEY".to_string(), "secret3".to_string()),
            (
                "HTTP_PROXY".to_string(),
                "http://user:pass@proxy".to_string(),
            ),
        ];
        let kept: Vec<String> = filter_env(vars).into_iter().map(|(k, _)| k).collect();
        assert_eq!(kept, vec!["PATH".to_string(), "HOME".to_string()]);
    }

    #[test]
    fn env_filter_keeps_windows_native_casing() {
        // Windows 네이티브 표기(Path/ComSpec/windir)가 정확 매칭에서 탈락해
        // 자식이 PATH를 잃던 회귀 방지.
        let vars = vec![
            ("Path".to_string(), "C:\\Windows\\System32".to_string()),
            (
                "ComSpec".to_string(),
                "C:\\Windows\\System32\\cmd.exe".to_string(),
            ),
            ("windir".to_string(), "C:\\Windows".to_string()),
            ("TUNA_BROKER_TOKEN".to_string(), "secret".to_string()),
        ];
        let kept: Vec<String> = filter_env(vars).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            kept,
            vec![
                "Path".to_string(),
                "ComSpec".to_string(),
                "windir".to_string()
            ]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn total_timeout_kills_periodically_outputting_child() {
        // idle은 넉넉하지만(계속 출력) 총시간 상한에 걸려야 한다.
        let mut spec = spec_from(
            "sh",
            &["-c", "while true; do echo tick; sleep 0.05; done"],
            60_000,
        );
        spec.total_timeout = Duration::from_millis(300);
        let started = Instant::now();
        match run_with_watchdog(&spec) {
            Err(RunError::Timeout(msg)) => assert!(msg.contains("총 실행시간"), "{msg}"),
            other => panic!("총시간 Timeout이어야 함: {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(5), "prompt kill");
    }

    #[cfg(not(windows))]
    #[test]
    fn cancel_signal_kills_child_and_reports_canceled() {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut spec = spec_idle_no_output(60_000);
        spec.cancel = Some(cancel.clone());
        let setter = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            setter.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        match run_with_watchdog(&spec) {
            Err(RunError::Canceled(_)) => {}
            other => panic!("Canceled여야 함: {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(5), "prompt kill");
    }

    #[cfg(not(windows))]
    #[test]
    fn stdout_cap_kills_flooding_child() {
        let mut spec = spec_from(
            "sh",
            &["-c", "while true; do printf '0123456789abcdef\\n'; done"],
            60_000,
        );
        spec.max_stdout_bytes = 64 * 1024;
        match run_with_watchdog(&spec) {
            Err(RunError::Io(msg)) => assert!(msg.contains("상한"), "{msg}"),
            other => panic!("상한 초과 Io여야 함: {other:?}"),
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn stderr_flood_is_drained_and_truncated_not_deadlocked() {
        // stderr를 상한(256KiB)보다 많이 쏟고 정상 종료: 배수가 계속돼 데드락 없이 성공해야 한다.
        let spec = spec_from(
            "sh",
            &[
                "-c",
                "i=0; while [ $i -lt 20000 ]; do printf '0123456789abcdef0123456789abcdef\\n' >&2; i=$((i+1)); done; echo done",
            ],
            60_000,
        );
        let out = run_with_watchdog(&spec).expect("stderr 폭주에도 정상 종료");
        assert!(out.contains("done"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_finds_cmd_in_dir() {
        let dir = std::env::temp_dir().join("tuna_resolve_test");
        let _ = std::fs::create_dir_all(&dir);
        let cmd = dir.join("mytool.cmd");
        std::fs::write(&cmd, "@echo off\r\n").unwrap();
        // 확장자 없는 "mytool" -> dir의 mytool.cmd 풀경로.
        let got = resolve_bin_in("mytool", std::slice::from_ref(&dir));
        assert_eq!(got.as_deref(), Some(cmd.to_str().unwrap()));
        let _ = std::fs::remove_file(&cmd);
    }

    #[cfg(windows)]
    #[test]
    fn resolve_keeps_bin_with_extension() {
        // 이미 .cmd면 탐색 안 하고 None(=원본 유지 신호).
        assert!(resolve_bin_in("foo.cmd", &[]).is_none());
    }

    #[test]
    fn resolve_bin_noop_for_pathed() {
        // 경로/확장자 있으면 원본 그대로(크로스플랫폼 불변 가지).
        let p = "some/dir/tool.sh";
        assert_eq!(resolve_bin(p), p);
    }
}
