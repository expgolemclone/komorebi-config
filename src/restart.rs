use crate::{
    config,
    log::Log,
    model::{self, Screen, Stability},
    process::{self, Job},
    windows::{
        display::{self, Adapter},
        poll, processes,
    },
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use windows::{
    Win32::System::Registry::{HKEY_CURRENT_USER, REG_DWORD, RegSetKeyValueW},
    core::w,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(120);
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

pub trait Backend {
    type Prepared;
    type Attempt;
    fn prepare(&self, recover: bool) -> Result<Self::Prepared>;
    fn stop(&self, prepared: &Self::Prepared) -> Result<()>;
    fn recover(&self, prepared: &Self::Prepared) -> Result<()>;
    fn start(&self, prepared: &Self::Prepared) -> Result<Self::Attempt>;
    fn verify(&self, prepared: &Self::Prepared) -> Result<()>;
    fn release(&self, attempt: Self::Attempt);
    fn abort(&self, attempt: Self::Attempt) -> Result<()>;
}

pub fn run(backend: &impl Backend, recover: bool) -> Result<()> {
    let prepared = backend.prepare(recover)?;
    backend.stop(&prepared)?;
    if recover {
        backend.recover(&prepared)?;
    }
    let attempt = backend.start(&prepared)?;
    match backend.verify(&prepared) {
        Ok(()) => {
            backend.release(attempt);
            Ok(())
        }
        Err(error) => {
            if let Err(cleanup) = backend.abort(attempt) {
                bail!("{error:#}; startup cleanup failed: {cleanup:#}");
            }
            Err(error)
        }
    }
}

pub struct Native<'a> {
    pub root: PathBuf,
    pub log: &'a Log,
}

pub struct Prepared {
    komorebic: PathBuf,
    path: OsString,
    screens: Vec<Screen>,
    startup: tempfile::TempPath,
    programs: [PathBuf; 3],
    adapter: Option<Adapter>,
    pnputil: Option<PathBuf>,
}

fn installed(name: &str) -> Result<PathBuf> {
    which::which(name)
        .with_context(|| format!("{name} is not installed or not on PATH"))?
        .canonicalize()
        .with_context(|| format!("resolving {name}"))
}

fn single_process(count: usize) -> Result<bool> {
    ensure!(
        count <= 1,
        "multiple managed processes during readiness: {count}"
    );
    Ok(count == 1)
}

impl Native<'_> {
    fn invocation(&self, prepared: &Prepared, program: &Path, arguments: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(arguments)
            .env("PATH", &prepared.path)
            .env("KOMOREBI_CONFIG_HOME", &self.root)
            .env("WHKD_CONFIG_HOME", &self.root);
        command
    }

    fn command(
        &self,
        prepared: &Prepared,
        arguments: &[&str],
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        self.log
            .event(format!("komorebic: {}", arguments.join(" ")))?;
        process::capture(
            self.invocation(prepared, &prepared.komorebic, arguments),
            timeout,
        )
    }
}

impl Backend for Native<'_> {
    type Prepared = Prepared;
    type Attempt = Job;

    fn prepare(&self, recover: bool) -> Result<Prepared> {
        self.log.event("preflight")?;
        let executable = env::current_exe().context("resolving the running native helper")?;
        let mut configuration = config::read(&self.root)?;
        let version = config::schema_version(&configuration)?.to_owned();
        let komorebic = installed("komorebic.exe")?;
        let komorebi = installed("komorebi.exe")?;
        let whkd = installed("whkd.exe")?;
        ensure!(
            komorebic.parent() == komorebi.parent(),
            "komorebic and komorebi resolve to different installations"
        );
        let mut directories: Vec<_> = [&komorebic, &whkd, &executable]
            .into_iter()
            .map(|path| {
                path.parent()
                    .context("executable has no directory")
                    .map(PathBuf::from)
            })
            .collect::<Result<_>>()?;
        let inherited = env::var_os("PATH").context("PATH is missing")?;
        for directory in env::split_paths(&inherited) {
            if !directories.iter().any(|path| {
                path.to_string_lossy()
                    .eq_ignore_ascii_case(&directory.to_string_lossy())
            }) {
                directories.push(directory);
            }
        }
        let path = env::join_paths(directories)?;
        let screens = display::screens()?;
        let (adapter, pnputil) = if recover {
            let adapters = display::healthy_adapters()?;
            ensure!(
                adapters.len() == 1,
                "expected exactly one healthy display adapter, found {}",
                adapters.len()
            );
            (
                adapters.into_iter().next(),
                Some(config::system_tool("System32/pnputil.exe")?),
            )
        } else {
            (None, None)
        };
        let bar = komorebi
            .parent()
            .context("komorebi directory is missing")?
            .join("komorebi-bar.exe");
        model::configure_monitors(&mut configuration, &screens)?;
        let mut staged = tempfile::Builder::new()
            .suffix(".json")
            .tempfile_in(config::data_directory()?)?;
        serde_json::to_writer(&mut staged, &configuration)?;
        let prepared = Prepared {
            komorebic,
            path,
            screens,
            startup: staged.into_temp_path(),
            programs: [komorebi, whkd, bar],
            adapter,
            pnputil,
        };
        let actual = process::capture(
            self.invocation(&prepared, &prepared.komorebic, &["--version"]),
            COMMAND_TIMEOUT,
        )?;
        let actual = std::str::from_utf8(&actual)?;
        ensure!(
            actual.lines().next() == Some(format!("komorebic {version}").as_str()),
            "installed komorebic version does not match configured schema {version}"
        );
        self.log
            .event("validating configuration with installed komorebic")?;
        let mut check = self.invocation(
            &prepared,
            &prepared.komorebic,
            &["check", "--komorebi-config"],
        );
        check.arg(&prepared.startup);
        process::capture(check, COMMAND_TIMEOUT)
            .context("installed komorebic rejected the configuration before shutdown")?;
        // Detect conflicting same-session installations before any stop or setting mutation.
        processes::find(&prepared.programs, false)?;
        Ok(prepared)
    }

    fn stop(&self, prepared: &Prepared) -> Result<()> {
        self.log.event("stopping managed processes")?;
        let timeout = 1000u32;
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                w!("Control Panel\\Desktop"),
                w!("LowLevelHooksTimeout"),
                REG_DWORD.0,
                Some((&timeout as *const u32).cast()),
                std::mem::size_of_val(&timeout) as u32,
            )
            .ok()?;
        }
        processes::stop(&prepared.programs, || {
            self.command(prepared, &["stop"], COMMAND_TIMEOUT)?;
            Ok(())
        })
    }

    fn recover(&self, prepared: &Prepared) -> Result<()> {
        let adapter = prepared
            .adapter
            .as_ref()
            .context("display recovery was not prepared")?;
        let pnputil = prepared
            .pnputil
            .as_ref()
            .context("PnPUtil was not prepared")?;
        self.log
            .event(format!("recovering display adapter {}", adapter.instance))?;
        let mut command = Command::new(pnputil);
        command
            .arg("/restart-device")
            .arg(display::adapter_argument(adapter)?);
        process::capture(command, Duration::from_secs(60))?;
        let mut stable = Stability::default();
        let mut last_sample = String::new();
        poll(Duration::from_secs(30), Duration::from_millis(200), |_| {
            let sample = display::healthy_adapters().and_then(|adapters| {
                let screens = display::screens()?;
                Ok(adapters.contains(adapter) && screens == prepared.screens)
            });
            let matches = match sample {
                Ok(matches) => {
                    last_sample = format!("adapter and screen geometry match: {matches}");
                    matches
                }
                Err(error) => {
                    last_sample = format!("{error:#}");
                    false
                }
            };
            Ok(stable.sample(matches, 5).then_some(()))
        })
        .with_context(|| {
            format!("waiting for display pipeline recovery; last sample: {last_sample}")
        })?;
        self.log
            .event("restarting Windows Night Light (DisplayEnhancementService)")?;
        let mut command = Command::new(env::current_exe()?);
        command.arg("night-light-worker");
        process::capture(command, Duration::from_secs(10))
            .context("bounded Night Light recovery")?;
        Ok(())
    }

    fn start(&self, prepared: &Prepared) -> Result<Job> {
        // The upstream launcher supplies the hidden interactive startup required by
        // komorebi's AllowSetForegroundWindow check. CREATE_NO_WINDOW is not equivalent.
        // Publish the preflighted file only after the old daemon has stopped watching it.
        let startup = prepared
            .startup
            .with_file_name("komorebi-config.generated.json");
        std::fs::rename(&prepared.startup, &startup).context("publishing startup configuration")?;
        self.log
            .event("starting komorebi with upstream background launcher")?;
        let mut command = self.invocation(
            prepared,
            &prepared.komorebic,
            &["start", "--clean-state", "--whkd", "--config"],
        );
        command.arg(startup);
        let mut attempt = process::start(command, &self.log.output()?)?;
        attempt.wait_success(LAUNCH_TIMEOUT)?;
        self.log.event(format!(
            "upstream launcher PID {} exited successfully; retaining descendants until verification",
            attempt.id()
        ))?;
        Ok(attempt)
    }

    fn verify(&self, prepared: &Prepared) -> Result<()> {
        self.log
            .event("waiting for configured monitors and managed processes")?;
        let mut failure = String::new();
        poll(STARTUP_TIMEOUT, Duration::from_millis(200), |remaining| {
            let running = processes::find(&prepared.programs, false)?;
            let [komorebi, whkd, bar] = &prepared.programs;
            let count = |path: &Path| running.iter().filter(|p| p.executable == path).count();
            ensure!(count(bar) == 0, "unexpected komorebi-bar process");
            for path in [komorebi, whkd] {
                if !single_process(count(path))? {
                    failure = format!("{} has not started yet", path.display());
                    return Ok(None);
                }
            }
            let state = self.command(prepared, &["state"], remaining.min(Duration::from_secs(2)));
            match state.and_then(|json| model::verify_state(&json, &prepared.screens)) {
                Ok(()) => Ok(Some(())),
                Err(error) => {
                    failure = format!("{error:#}");
                    Ok(None)
                }
            }
        })
        .with_context(|| format!("komorebi startup verification failed; last probe: {failure}"))?;
        ensure!(
            display::screens()? == prepared.screens,
            "physical monitor topology changed during startup"
        );
        self.log
            .event("verified monitors, layouts, and managed processes")
    }

    fn release(&self, attempt: Job) {
        attempt.release();
    }
    fn abort(&self, mut attempt: Job) -> Result<()> {
        attempt.terminate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        events: RefCell<Vec<&'static str>>,
        fail: Option<&'static str>,
    }
    impl Fake {
        fn stage(&self, stage: &'static str) -> Result<()> {
            self.events.borrow_mut().push(stage);
            ensure!(self.fail != Some(stage), "injected {stage} failure");
            Ok(())
        }
    }
    impl Backend for Fake {
        type Prepared = ();
        type Attempt = ();
        fn prepare(&self, _: bool) -> Result<()> {
            self.stage("prepare")
        }
        fn stop(&self, _: &()) -> Result<()> {
            self.stage("stop")
        }
        fn recover(&self, _: &()) -> Result<()> {
            self.stage("recover")
        }
        fn start(&self, _: &()) -> Result<()> {
            self.stage("start")
        }
        fn verify(&self, _: &()) -> Result<()> {
            self.stage("verify")
        }
        fn release(&self, _: ()) {
            self.stage("release").unwrap();
        }
        fn abort(&self, _: ()) -> Result<()> {
            self.stage("abort")
        }
    }

    #[test]
    fn readiness_waits_for_delayed_start_but_rejects_duplicate_processes() {
        assert!(!single_process(0).unwrap());
        assert!(single_process(1).unwrap());
        assert!(single_process(2).is_err());
    }

    #[test]
    fn ordinary_restart_never_recovers_display_and_releases_only_after_verification() {
        let fake = Fake {
            events: RefCell::default(),
            fail: None,
        };
        run(&fake, false).unwrap();
        assert_eq!(
            *fake.events.borrow(),
            ["prepare", "stop", "start", "verify", "release"]
        );
    }

    #[test]
    fn recovery_happens_between_stop_and_start_only_when_explicit() {
        let fake = Fake {
            events: RefCell::default(),
            fail: None,
        };
        run(&fake, true).unwrap();
        assert_eq!(
            *fake.events.borrow(),
            ["prepare", "stop", "recover", "start", "verify", "release"]
        );
    }

    #[test]
    fn preflight_failure_does_not_stop_anything() {
        let fake = Fake {
            events: RefCell::default(),
            fail: Some("prepare"),
        };
        assert!(run(&fake, true).is_err());
        assert_eq!(*fake.events.borrow(), ["prepare"]);
    }

    #[test]
    fn failed_verification_aborts_without_release() {
        let fake = Fake {
            events: RefCell::default(),
            fail: Some("verify"),
        };
        assert!(run(&fake, false).is_err());
        assert_eq!(
            *fake.events.borrow(),
            ["prepare", "stop", "start", "verify", "abort"]
        );
    }
}
