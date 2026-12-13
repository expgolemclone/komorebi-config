use komorebi_config::{
    log::Log,
    process,
    restart::STARTUP_TIMEOUT,
    windows::{privilege::RestartLock, processes},
};
use std::{
    ffi::OsStr,
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
    System::Threading::{
        CREATE_NO_WINDOW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    },
};

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_process-fixture"))
}
fn command(arguments: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Command {
    let mut command = Command::new(fixture());
    command.args(arguments);
    command
}

fn read_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "fixture did not report its PID: {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn ended(pid: u32) -> bool {
    match unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    } {
        Ok(handle) => {
            let ended = unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
            unsafe {
                CloseHandle(handle).unwrap();
            }
            ended
        }
        Err(error)
            if error.code() == windows::core::HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) =>
        {
            true
        }
        Err(error) => panic!("opening fixture {pid}: {error}"),
    }
}

struct Descendant(u32);
impl Drop for Descendant {
    fn drop(&mut self) {
        if let Ok(handle) =
            unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, self.0) }
        {
            unsafe {
                let _ = TerminateProcess(handle, 1);
                WaitForSingleObject(handle, 2000);
                let _ = CloseHandle(handle);
            }
        }
    }
}

fn assert_ended(pid: u32) {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    while !ended(pid) {
        assert!(
            Instant::now() < deadline,
            "descendant {pid} survived job cleanup"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn shutdown_waits_for_daemon_and_never_force_kills_on_request_failure() {
    let dir = tempfile::tempdir().unwrap();
    let programs = ["daemon", "keys", "bar"].map(|name| {
        dir.path()
            .join(format!("shutdown-{}-{name}.exe", std::process::id()))
    });
    fs::copy(fixture(), &programs[0]).unwrap();
    let mut daemon = Command::new(&programs[0])
        .arg("await-shutdown")
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let rejected = processes::stop(&programs, || anyhow::bail!("stop rejected")).unwrap_err();
    assert!(format!("{rejected:#}").contains("stop rejected"));
    assert!(daemon.try_wait().unwrap().is_none());
    processes::stop(&programs, || {
        drop(daemon.stdin.take());
        Ok(())
    })
    .unwrap();
    assert!(daemon.try_wait().unwrap().unwrap().success());
    processes::stop(&programs, || panic!("daemon is already stopped")).unwrap();
}

#[test]
fn native_argv_preserves_unicode_spaces_quotes_empty_and_trailing_slashes() {
    let args = [
        "",
        "設定 with spaces",
        "quoted\"value",
        "C:\\path with spaces\\",
        "& | % $ ;",
        "\\\\server\\share\\",
    ];
    let mut command = command(["arguments"]);
    command.args(args);
    let result = process::capture(command, Duration::from_secs(5)).unwrap();
    assert_eq!(
        serde_json::from_slice::<Vec<String>>(&result).unwrap(),
        args
    );
}

#[test]
fn failure_contains_exit_code_and_both_output_streams() {
    let error = process::capture(command(["failure"]), Duration::from_secs(5)).unwrap_err();
    let detail = format!("{error:#}");
    for expected in ["7", "stdout: output detail", "stderr: error detail"] {
        assert!(detail.contains(expected), "{detail}");
    }
}

#[test]
fn excessive_output_fails_without_unbounded_memory_or_deadlock() {
    let started = Instant::now();
    let error = process::capture(command(["flood"]), Duration::from_secs(5)).unwrap_err();
    assert!(format!("{error:#}").contains("output limit"));
    assert!(started.elapsed() < Duration::from_secs(8));
}

#[test]
fn timeout_terminates_the_entire_owned_tree() {
    let temporary = tempfile::tempdir().unwrap();
    let pid_file = temporary.path().join("descendant.pid");
    let command = command([OsStr::new("tree"), pid_file.as_os_str(), OsStr::new("stay")]);
    let error = process::capture(command, Duration::from_millis(1500)).unwrap_err();
    assert!(format!("{error:#}").contains("timed out"));
    let descendant = Descendant(read_pid(&pid_file));
    assert_ended(descendant.0);
}

#[test]
fn completed_finite_command_does_not_leave_background_children() {
    let temporary = tempfile::tempdir().unwrap();
    let pid_file = temporary.path().join("descendant.pid");
    process::capture(
        command([OsStr::new("tree"), pid_file.as_os_str()]),
        Duration::from_secs(5),
    )
    .unwrap();
    let descendant = Descendant(read_pid(&pid_file));
    assert_ended(descendant.0);
}

#[test]
fn unverified_daemon_jobs_reap_descendants_even_after_the_root_exits() {
    let temporary = tempfile::tempdir().unwrap();
    let log = Log::open(&temporary.path().join("restart.log")).unwrap();
    for mode in ["failed-tree", "tree"] {
        let pid_file = temporary.path().join(format!("{mode}.pid"));
        let job = process::start(
            command([OsStr::new(mode), pid_file.as_os_str()]),
            &log.output().unwrap(),
        )
        .unwrap();
        let descendant = Descendant(read_pid(&pid_file));
        assert_ended(job.id());
        assert!(!ended(descendant.0));
        drop(job);
        assert_ended(descendant.0);
    }
}

#[test]
fn successful_handoff_survives_slow_startup_and_later_launches_without_waiting_for_daemon_eof() {
    for mode in ["tree", "slow-tree"] {
        let temporary = tempfile::tempdir().unwrap();
        let log = Log::open(&temporary.path().join("restart.log")).unwrap();
        let pid_file = temporary.path().join("descendant.pid");
        let mut job = process::start(
            command([OsStr::new(mode), pid_file.as_os_str()]),
            &log.output().unwrap(),
        )
        .unwrap();
        job.wait_success(STARTUP_TIMEOUT).unwrap();
        let descendant = Descendant(read_pid(&pid_file));
        assert!(!ended(descendant.0));
        job.release();
        process::capture(command(["arguments", "later"]), Duration::from_secs(5)).unwrap();
        assert!(
            !ended(descendant.0),
            "later launch reaped a successfully handed-off tree"
        );
    }
}

#[test]
fn failed_launcher_preserves_ownership_until_cleanup() {
    let temporary = tempfile::tempdir().unwrap();
    let log = Log::open(&temporary.path().join("restart.log")).unwrap();
    let pid_file = temporary.path().join("descendant.pid");
    let mut job = process::start(
        command([OsStr::new("failed-tree"), pid_file.as_os_str()]),
        &log.output().unwrap(),
    )
    .unwrap();
    let descendant = Descendant(read_pid(&pid_file));
    assert!(format!("{:#}", job.wait_success(STARTUP_TIMEOUT).unwrap_err()).contains('9'));
    drop(job);
    assert_ended(descendant.0);
}

#[test]
fn direct_daemon_jobs_stay_owned_until_verified_handoff() {
    let temporary = tempfile::tempdir().unwrap();
    let log = Log::open(&temporary.path().join("restart.log")).unwrap();
    let mut jobs = Vec::new();
    let mut daemons = Vec::new();
    for name in ["komorebi", "whkd"] {
        let pid_file = temporary.path().join(format!("{name}.pid"));
        let job = process::start(
            command([OsStr::new("sleep"), pid_file.as_os_str()]),
            &log.output().unwrap(),
        )
        .unwrap();
        let daemon = Descendant(read_pid(&pid_file));
        assert_eq!(job.id(), daemon.0);
        assert!(!ended(daemon.0));
        jobs.push(job);
        daemons.push(daemon);
    }
    let owned = jobs.pop().unwrap();
    jobs.pop().unwrap().release();
    drop(owned);
    assert_ended(daemons[1].0);
    assert!(!ended(daemons[0].0));
    process::capture(command(["arguments", "later"]), Duration::from_secs(5)).unwrap();
    assert!(!ended(daemons[0].0));
}

#[test]
fn nested_native_jobs_remain_owned_by_the_outer_attempt() {
    let temporary = tempfile::tempdir().unwrap();
    let pid_file = temporary.path().join("descendant.pid");
    let log_path = temporary.path().join("restart.log");
    let log = Log::open(&log_path).unwrap();
    let job = process::start(
        command([
            OsStr::new("nested-tree"),
            pid_file.as_os_str(),
            log_path.as_os_str(),
        ]),
        &log.output().unwrap(),
    )
    .unwrap();
    let descendant = Descendant(read_pid(&pid_file));
    assert!(!ended(descendant.0));
    drop(job);
    assert_ended(descendant.0);
}

#[cfg(feature = "live-tests")]
fn supervisor_case(mode: &str, succeeds: bool) {
    let temporary = tempfile::tempdir().unwrap();
    let runner = which::which("task-runner.exe")
        .expect("task-runner.exe must be installed and on PATH for live tests");
    let pid_file = temporary.path().join("descendant.pid");
    let log_path = temporary.path().join("native.log");
    let log = Log::open(&log_path).unwrap();
    let mut command = Command::new(runner);
    command
        .args(["run", "--task-identity"])
        .arg(format!(
            "\\NativeKomorebiTest-{mode}-{}",
            std::process::id()
        ))
        .arg("--program")
        .arg(fixture())
        .arg("--handoff")
        .arg("--working-directory")
        .arg(temporary.path())
        .arg("--state-directory")
        .arg(temporary.path())
        .args(["--arg", mode])
        .arg("--arg")
        .arg(&pid_file)
        .arg("--arg")
        .arg(&log_path);
    if succeeds {
        let job = process::start(command, &log.output().unwrap()).unwrap();
        let descendant = Descendant(read_pid(&pid_file));
        assert_ended(job.id());
        assert!(!ended(descendant.0));
        drop(job);
        assert_ended(descendant.0);
    } else {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(log.output().unwrap())
            .stderr(log.output().unwrap())
            .spawn()
            .unwrap();
        let _supervisor = Descendant(child.id());
        let descendant = Descendant(read_pid(&pid_file));
        assert!(!ended(descendant.0));
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        assert_ended(descendant.0);
    }
}

#[cfg(feature = "live-tests")]
#[test]
fn installed_supervisor_hands_off_nested_native_jobs() {
    supervisor_case("nested-tree", true);
}

#[cfg(feature = "live-tests")]
#[test]
fn installed_supervisor_interruption_reaps_nested_native_jobs() {
    supervisor_case("nested-stay", false);
}

#[test]
fn child_environment_is_scoped_and_can_remove_variables() {
    let mut child = command(["environment", "KOMOREBI_TEST_ONLY"]);
    child.env("KOMOREBI_TEST_ONLY", "child value");
    assert_eq!(
        process::capture(child, Duration::from_secs(5)).unwrap(),
        b"child value"
    );
    let mut cleared = command(["environment", "KOMOREBI_TEST_ONLY"]);
    cleared
        .env("KOMOREBI_TEST_ONLY", "child value")
        .env_remove("KOMOREBI_TEST_ONLY");
    assert!(
        process::capture(cleared, Duration::from_secs(5))
            .unwrap()
            .is_empty()
    );
    assert!(std::env::var_os("KOMOREBI_TEST_ONLY").is_none());
}

#[test]
fn native_command_preserves_its_working_directory() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().join("日本語's working directory");
    fs::create_dir(&directory).unwrap();
    let mut command = command(["working-directory"]);
    command.current_dir(&directory);
    let output = process::capture(command, Duration::from_secs(5)).unwrap();
    let actual: PathBuf = serde_json::from_slice(&output).unwrap();
    assert_eq!(
        actual.canonicalize().unwrap(),
        directory.canonicalize().unwrap()
    );
}

#[test]
fn named_lock_serializes_separate_processes() {
    let name = format!("Local\\komorebi-fixture-{}", std::process::id());
    let guard = RestartLock::named(&name).unwrap().unwrap();
    assert!(process::capture(command(["lock", &name]), Duration::from_secs(5)).is_err());
    drop(guard);
    process::capture(command(["lock", &name]), Duration::from_secs(5)).unwrap();
}

#[test]
fn early_restart_errors_are_logged_even_with_nul_output_handles() {
    let temporary = tempfile::tempdir().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_komorebi-config"))
        .args(["restart", "--config-directory"])
        .arg(temporary.path())
        .env("LOCALAPPDATA", temporary.path())
        .env("SystemRoot", temporary.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    let log = fs::read_to_string(temporary.path().join("komorebi/restart.log")).unwrap();
    assert!(log.contains("restart failed:"));
    assert!(log.contains("configuration file is missing:"));
    assert!(!log.contains("stopping managed processes"));
}

#[cfg(not(debug_assertions))]
#[test]
fn release_entrypoint_does_not_allocate_a_console() {
    let image = fs::read(env!("CARGO_BIN_EXE_komorebi-config")).unwrap();
    let pe = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&image[pe..pe + 4], b"PE\0\0");
    let subsystem = pe + 24 + 68;
    assert_eq!(
        u16::from_le_bytes(image[subsystem..subsystem + 2].try_into().unwrap()),
        2
    );
}

#[test]
fn cli_help_and_version_are_native_and_do_not_start_the_desktop() {
    for argument in ["--help", "--version"] {
        let result = Command::new(env!("CARGO_BIN_EXE_komorebi-config"))
            .arg(argument)
            .output()
            .unwrap();
        assert!(result.status.success());
        assert!(
            String::from_utf8(result.stdout)
                .unwrap()
                .contains("komorebi-config")
        );
    }
    let result = Command::new(env!("CARGO_BIN_EXE_komorebi-config"))
        .args(["restart", "--origin-sid", "S-1-5"])
        .output()
        .unwrap();
    assert!(!result.status.success());
}
