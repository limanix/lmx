//! Host-owned operations of `lmxd`. The socket accepts generation IDs, never
//! executable paths, environment overrides or command lines. Each invocation
//! runs one configured command inside its existing Solti workload context.

use crate::{
    capture::Capture,
    environment,
    journal::Journal,
    paths::{self, Paths},
    runs::Tracked,
};
use lmx_model::{ApplyPhase, RunState, Tools};
use solti::{
    Context, Workload,
    process::{self, Command, Local},
};
use std::{fs, sync::Arc, time::Duration};

/// Discard larger build lines whole. Apply followers receive a bounded prefix.
const BUILD_LINE_LIMIT: usize = 64 * 1024;

/// `PATH` of the system tasks: the tools of the running system, as the host's login shell had them.
const SYSTEM_PATH: &str = "/run/current-system/sw/bin";

/// Shell script that lists garbage-collector roots, leaving out those that always exist: running
/// processes, runtime state and the system profile. `$1` is `nix-store` and `$2` is `grep`. Its exit
/// status is ignored, as the platform's store guard ignored it.
const ROOTS_SCRIPT: &str = r#""$1" --gc --print-roots | "$2" -E -v -e '^"?/proc/' -e '^"?/run/' -e '^"?/nix/var/nix/profiles/system' -e '[{]censored[}]'
exit 0"#;

/// Shell script of the health check: every platform unit is active, and the development account
/// runs a command in its login shell, as the host checked a new generation. `$1` is `systemctl`,
/// `$2` `sudo`, `$3` `bash` and `$4` the account; the units follow. The last line names a failure.
const HEALTH_SCRIPT: &str = r#"systemctl=$1 sudo=$2 bash=$3 user=$4
shift 4
for unit in "$@"; do
  "$systemctl" is-active --quiet -- "$unit" || { echo "$unit is not active"; exit 1; }
done
"$sudo" --set-home --user "$user" -- "$bash" --login -c 'cd -- "$HOME" && exec "$@"' limanix-command true \
  || { echo "$user cannot run a command"; exit 1; }"#;

/// Shell script of finalize: remove the older generations of the system profile, then rewrite the
/// boot entries so they offer only what is kept. `$1` is `nix-env`, `$2` the profile and `$3`
/// `systemd-run`.
///
/// `switch-to-configuration` runs in its own unit, as `nixos-rebuild` runs it: stopping `lmxd` or
/// cancelling the task never interrupts a boot loader update, and the shared unit name keeps it from
/// running beside one that `nixos-rebuild` started.
const FINALIZE_SCRIPT: &str = r#""$1" --profile "$2" --delete-generations old &&
"$3" --collect --no-ask-password --pipe --quiet --service-type=exec \
  --unit=nixos-rebuild-switch-to-configuration --wait "$2/bin/switch-to-configuration" boot"#;

/// Workload kinds of `lmxd`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Collects unreferenced store paths with `nix-store --gc`.
    StoreCollect,
    /// Prints the garbage-collector roots that keep store paths alive.
    StoreRoots,
    /// Builds the mounted generation for the next boot with `nixos-rebuild boot`.
    SystemApply,
    /// Checks that the booted generation works.
    SystemHealth,
    /// Removes the older generations of the system profile and rewrites the boot entries.
    SystemFinalize,
}

impl Kind {
    /// Every kind, in declaration order.
    const ALL: [Self; 5] = [
        Self::StoreCollect,
        Self::StoreRoots,
        Self::SystemApply,
        Self::SystemHealth,
        Self::SystemFinalize,
    ];

    /// Kind name in owner status and journal records.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::StoreCollect => "StoreCollect",
            Self::StoreRoots => "StoreRoots",
            Self::SystemApply => "SystemApply",
            Self::SystemHealth => "SystemHealth",
            Self::SystemFinalize => "SystemFinalize",
        }
    }

    /// Prefix of the names of this kind's tasks; a counter follows it.
    pub(crate) const fn task_prefix(self) -> &'static str {
        match self {
            Self::StoreCollect => "store-collect",
            Self::StoreRoots => "store-roots",
            Self::SystemApply => "system-apply",
            Self::SystemHealth => "system-health",
            Self::SystemFinalize => "system-finalize",
        }
    }

    /// Kind of the task named `task`, such as `system-apply-3`.
    pub(crate) fn of_task(task: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| {
            task.strip_prefix(kind.task_prefix())
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|number| {
                    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                })
        })
    }
}

/// CPU and I/O priority of a collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    /// Normal priority; reserve uses it, because the host waits for the result.
    Normal,
    /// The lowest CPU priority and the idle I/O class, as the platform's store guard ran.
    Idle,
}

/// Closed set of operations accepted by the guest owner.
#[derive(Debug)]
pub(crate) enum Operation {
    /// Garbage collection at the priority of the first caller.
    Collect(Priority),
    /// Report the remaining garbage collector roots.
    Roots,
    /// Build the candidate identified by its validated generation marker.
    Apply(String),
    /// Check platform units and login.
    Health,
    /// Prune obsolete generations and refresh the boot menu.
    Finalize,
}

impl Operation {
    /// Public name and journal identity.
    pub(crate) fn kind(&self) -> Kind {
        match self {
            Self::Collect(_) => Kind::StoreCollect,
            Self::Roots => Kind::StoreRoots,
            Self::Apply(_) => Kind::SystemApply,
            Self::Health => Kind::SystemHealth,
            Self::Finalize => Kind::SystemFinalize,
        }
    }
}

/// One admitted job. The slot key may be shared across differently named jobs.
pub(crate) struct Input {
    /// One public run, even if the owner does more work after the process exits.
    pub(crate) run: Arc<Tracked>,
    /// Stable name used by log readers.
    pub(crate) name: String,
    /// Typed parameters selected by the owner.
    pub(crate) operation: Operation,
    /// Process deadline. System builds run until completion or cancellation.
    pub(crate) timeout: Option<Duration>,
    /// Per-invocation observers, detached from any client session.
    pub(crate) capture: Capture,
}

/// Failure before or during a guest operation.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// The host mount did not answer.
    #[error("generation inputs unavailable")]
    Unavailable,
    /// Candidate inputs have changed since admission.
    #[error("SystemApply generation {0:?} does not match its input marker")]
    Generation(String),
    /// Managed local process failure.
    #[error(transparent)]
    Process(#[from] process::Error),
}

/// What the runner needs to turn a task into a process.
#[derive(Clone, Debug)]
pub(crate) struct Setup {
    /// Shared budget including any deferred process cleanup.
    pub(crate) local: Local,
    /// Absolute paths of the programs the kinds run.
    pub(crate) tools: Tools,
    /// Guest locations.
    pub(crate) paths: Paths,
    /// Development account, which the health check runs a command as.
    pub(crate) user: String,
    /// Platform units the health check requires.
    pub(crate) units: Vec<String>,
}

impl Workload<Input> for Setup {
    type Output = ();
    type Error = Error;

    async fn run(&self, ctx: Context, input: Input) -> Result<(), Error> {
        let Input {
            run,
            name,
            operation,
            timeout,
            capture,
        } = input;
        run.progress(
            RunState::Running,
            matches!(operation, Operation::Apply(_)).then_some(ApplyPhase::Build),
        );
        let journal = Journal::new(name, operation.kind(), Arc::clone(&run));
        let ctx = ctx.with_output(capture.output().tee(journal.clone()));
        let mut command = if matches!(operation, Operation::Apply(_)) {
            // Re-check the marker after queueing, off the async worker.
            let setup = self.clone();
            ctx.run_until_cancelled(paths::blocking(move || process(&operation, &setup)))
                .await
                .ok_or(process::Error::Cancelled)?
                .ok_or(Error::Unavailable)??
        } else {
            process(&operation, self)?
        };
        if let Some(timeout) = timeout {
            command = command.timeout(timeout);
        }
        // The sinks consume lines as they arrive. Avoid retaining a second copy.
        let result = process::run_with(&ctx, &self.local, &command.capture_limit(0)).await;
        if let Ok(out) = &result
            && out.oversized_lines > 0
        {
            run.skipped(out.oversized_lines);
            if let Capture::Build(run) = &capture {
                run.skipped(out.oversized_lines);
            }
            ctx.emit(format!(
                "{} oversized output lines omitted",
                out.oversized_lines
            ));
        }
        journal.finished(result.as_ref().ok().and_then(|out| out.status.code()));
        Ok(result?.check()?)
    }
}

/// Resolve one host-approved operation. All untrusted values are separate
/// literal arguments. The process backend starts from an empty environment.
fn process(operation: &Operation, setup: &Setup) -> Result<Command, Error> {
    let tools = &setup.tools;
    Ok(match operation {
        Operation::Collect(priority) => {
            let command = match priority {
                Priority::Normal => Command::new(&tools.nix_store),
                Priority::Idle => Command::new(&tools.nice).args([
                    "-n",
                    "19",
                    &tools.ionice,
                    "-c",
                    "3",
                    &tools.nix_store,
                ]),
            };
            command.args(["--gc", "--quiet"])
        }
        Operation::Roots => {
            Command::new("/bin/sh").args(["-c", ROOTS_SCRIPT, "sh", &tools.nix_store, &tools.grep])
        }
        Operation::Apply(generation) => {
            let inputs = setup
                .paths
                .candidate(generation)
                .map_err(|_| Error::Generation(generation.clone()))?;
            let mut command = Command::new(&tools.nixos_rebuild)
                .args(["boot", "--flake"])
                .arg(format!("path:{}#runtime", inputs.join("flake").display()))
                .args(["--no-write-lock-file", "--no-update-lock-file"])
                .env("PATH", SYSTEM_PATH)
                .line_limit(BUILD_LINE_LIMIT);
            if let Ok(text) = fs::read_to_string(inputs.join("environment")) {
                command = command.envs(
                    environment::variables(&text)
                        .into_iter()
                        .filter(|(name, _)| name != "PATH"),
                );
            }
            command
        }
        Operation::Health => Command::new("/bin/sh")
            .args([
                "-c",
                HEALTH_SCRIPT,
                "sh",
                &tools.systemctl,
                &tools.sudo,
                &tools.bash,
                &setup.user,
            ])
            .args(&setup.units)
            .env("PATH", SYSTEM_PATH),
        Operation::Finalize => Command::new("/bin/sh")
            .args(["-c", FINALIZE_SCRIPT, "sh", &tools.nix_env])
            .arg(setup.paths.system_profile())
            .arg(&tools.systemd_run)
            .env("PATH", SYSTEM_PATH),
    })
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::PermissionsExt, path::Path, process::Command as StdCommand};

    use super::*;

    fn setup(root: &Path) -> Setup {
        Setup {
            local: Local::new(3).unwrap(),
            tools: Tools {
                ip: "/bin/ip".into(),
                systemctl: "/bin/systemctl".into(),
                nix_store: "/nix/bin/nix-store".into(),
                nice: "/bin/nice".into(),
                ionice: "/bin/ionice".into(),
                grep: "/bin/grep".into(),
                nixos_rebuild: "/bin/nixos-rebuild".into(),
                nix_env: "/bin/nix-env".into(),
                sudo: "/bin/sudo".into(),
                bash: "/bin/bash".into(),
                systemd_run: "/bin/systemd-run".into(),
                journalctl: "/bin/journalctl".into(),
            },
            paths: Paths::new(root.to_path_buf()),
            user: "dev".into(),
            units: vec!["sshd.service".into(), "lmx.socket".into()],
        }
    }

    #[test]
    fn collects_at_normal_priority() {
        let process = process(
            &Operation::Collect(Priority::Normal),
            &setup(Path::new("/")),
        )
        .expect("valid process");
        assert_eq!(process.program(), Path::new("/nix/bin/nix-store"));
        assert_eq!(process.arguments(), ["--gc", "--quiet"]);
    }

    #[test]
    fn collects_for_the_guard_at_idle_priority() {
        let process = process(&Operation::Collect(Priority::Idle), &setup(Path::new("/")))
            .expect("valid process");
        assert_eq!(process.program(), Path::new("/bin/nice"));
        assert_eq!(
            process.arguments(),
            [
                "-n",
                "19",
                "/bin/ionice",
                "-c",
                "3",
                "/nix/bin/nix-store",
                "--gc",
                "--quiet"
            ]
        );
    }

    #[test]
    fn lists_roots_through_the_configured_tools() {
        let process = process(&Operation::Roots, &setup(Path::new("/"))).expect("valid process");
        assert_eq!(process.program(), Path::new("/bin/sh"));
        assert_eq!(process.arguments()[..2], ["-c", ROOTS_SCRIPT]);
        assert_eq!(
            process.arguments()[2..],
            ["sh", "/nix/bin/nix-store", "/bin/grep"]
        );
    }

    #[test]
    fn rejects_generation_traversal_and_a_replaced_marker_before_launch() {
        let root = tempfile::tempdir().unwrap();
        let setup = setup(root.path());
        let inputs = setup.paths.generation("g1").unwrap();
        fs::create_dir_all(inputs.join("flake")).unwrap();
        fs::write(inputs.join("flake/runtime.json"), r#"{"generation":"g2"}"#).unwrap();
        for generation in ["g1", "../g1", "/g1"] {
            assert!(matches!(
                process(&Operation::Apply(generation.into()), &setup),
                Err(Error::Generation(_))
            ));
        }
    }

    #[test]
    fn builds_the_mounted_flake_with_the_users_environment() {
        let root = tempfile::tempdir().expect("temporary root");
        let setup = setup(root.path());
        let inputs = setup.paths.generation("g1").expect("valid generation");
        fs::create_dir_all(inputs.join("flake")).expect("create the generation mount");
        fs::write(inputs.join("flake/runtime.json"), r#"{"generation":"g1"}"#)
            .expect("write marker");
        fs::write(
            inputs.join("environment"),
            "HTTP_PROXY=\"http://proxy:3128\"\nPATH=\"/opt/bin\"\n",
        )
        .expect("write the environment");

        let process = process(&Operation::Apply("g1".into()), &setup).expect("valid process");
        assert_eq!(process.program(), Path::new("/bin/nixos-rebuild"));
        let flake = format!(
            "path:{}/mnt/limanix/g1/flake#runtime",
            root.path().display()
        );
        assert_eq!(
            process.arguments(),
            [
                "boot",
                "--flake",
                flake.as_str(),
                "--no-write-lock-file",
                "--no-update-lock-file"
            ]
        );
        assert_eq!(process.environment().len(), 2);
        assert_eq!(
            process
                .environment()
                .get(std::ffi::OsStr::new("PATH"))
                .unwrap(),
            SYSTEM_PATH
        );
        assert_eq!(
            process
                .environment()
                .get(std::ffi::OsStr::new("HTTP_PROXY"))
                .unwrap(),
            "http://proxy:3128"
        );
    }

    #[test]
    fn checks_health_with_the_units_and_the_account() {
        let process = process(&Operation::Health, &setup(Path::new("/"))).expect("valid process");
        assert_eq!(process.program(), Path::new("/bin/sh"));
        assert_eq!(
            process.arguments()[2..],
            [
                "sh",
                "/bin/systemctl",
                "/bin/sudo",
                "/bin/bash",
                "dev",
                "sshd.service",
                "lmx.socket"
            ]
        );
    }

    #[test]
    fn finalizes_the_system_profile() {
        let process = process(&Operation::Finalize, &setup(Path::new("/"))).expect("valid process");
        assert_eq!(process.arguments()[1], FINALIZE_SCRIPT);
        assert_eq!(
            process.arguments()[2..],
            [
                "sh",
                "/bin/nix-env",
                "/nix/var/nix/profiles/system",
                "/bin/systemd-run"
            ]
        );
        assert_eq!(
            process
                .environment()
                .get(std::ffi::OsStr::new("PATH"))
                .unwrap(),
            SYSTEM_PATH
        );
    }

    #[test]
    fn the_roots_report_leaves_out_the_roots_that_always_exist() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let nix_store = directory.path().join("nix-store");
        fs::write(
            &nix_store,
            r#"#!/bin/sh
printf '%s\n' \
  '"/proc/1/maps" -> /nix/store/aaaa-glibc' \
  '/proc/2/environ -> /nix/store/bbbb-bash' \
  '/run/booted-system -> /nix/store/cccc-system' \
  '/nix/var/nix/profiles/system-42-link -> /nix/store/dddd-system' \
  '{censored} -> /nix/store/eeee-secret' \
  '/home/dev/project/.direnv/flake-inputs/ffff-source -> /nix/store/ffff-source'
"#,
        )
        .expect("write nix-store");
        fs::set_permissions(&nix_store, fs::Permissions::from_mode(0o755))
            .expect("make nix-store executable");
        let grep = std::env::var_os("PATH")
            .iter()
            .flat_map(std::env::split_paths)
            .map(|directory| directory.join("grep"))
            .find(|path| path.is_file())
            .expect("grep is in PATH");

        let output = StdCommand::new("/bin/sh")
            .args(["-c", ROOTS_SCRIPT, "sh"])
            .arg(&nix_store)
            .arg(grep)
            .output()
            .expect("run the roots report");
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stderr), "");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "/home/dev/project/.direnv/flake-inputs/ffff-source -> /nix/store/ffff-source\n"
        );
    }

    #[test]
    fn maps_task_names_to_the_public_kinds() {
        for kind in Kind::ALL {
            assert_eq!(
                Kind::ALL.iter().filter(|k| k.name() == kind.name()).count(),
                1
            );
            let task = format!("{}-12", kind.task_prefix());
            assert_eq!(Kind::of_task(&task), Some(kind));
        }
        assert_eq!(Kind::of_task("system-apply"), None);
        assert_eq!(Kind::of_task("system-apply-x"), None);
    }
}
