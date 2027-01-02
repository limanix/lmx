//! `lmx` with a running `lmxd`: the owner part of `status`, `op`, `store reserve`, `apply` and
//! the wait for a converged generation.

use std::{
    env, fs,
    io::{BufRead, BufReader},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use lmx_model::{Config, DiskUsage};
use lmxd::{Daemon, GuardSchedule, ObserverSchedule, Options, UsageSource};
use serde_json::{Value, json};
use tokio::{net::UnixListener, runtime::Runtime, sync::oneshot, task::JoinHandle};

const NIX_STORE: &str = r#"#!/bin/sh
root=$(@dirname@ "$(@dirname@ "$0")")
printf '%s\n' "$*" >> "$root/calls"
case "$*" in
  "--gc --quiet")
    while [ -e "$root/hold-collection" ]; do @sleep@ 0.1; done
    @sleep@ 2
    @cp@ "$root/disk-after.json" "$root/disk.json" ;;
  "--gc --print-roots")
    echo '/proc/1/environ -> /nix/store/aaaa-glibc'
    echo '/home/dev/project/.direnv/flake-inputs/cccc-source -> /nix/store/cccc-source' ;;
esac
"#;

const NIXOS_REBUILD: &str = r#"#!/bin/sh
root=${0%/bin/*}
printf 'nixos-rebuild %s\n' "$*" >> "$root/calls"
echo "building the system configuration..." >&2
echo "HTTP_PROXY=$HTTP_PROXY"
case $(@cat@ "$root/build" 2>/dev/null) in
  fail) echo "error: builder for 'system.drv' failed" >&2; exit 1 ;;
  hang) exec @sleep@ 60 ;;
esac
while [ "$#" -gt 0 ]; do
  if [ "$1" = --flake ]; then flake=$2; break; fi
  shift
done
flake=${flake#path:}
flake=${flake%#runtime}
@cp@ "$flake/runtime.json" "$root/nix/var/nix/profiles/system/etc/lmx/config.json"
"#;

const NIX_ENV: &str = r#"#!/bin/sh
root=${0%/bin/*}
printf 'nix-env %s\n' "$*" >> "$root/calls"
@rm@ -f "$2-1-link"
"#;

const SWITCH_TO_CONFIGURATION: &str = r#"#!/bin/sh
root=${0%/nix/var/nix/profiles/system/bin/*}
printf 'switch-to-configuration %s\n' "$*" >> "$root/calls"
if [ "$(@cat@ "$root/finalize" 2>/dev/null)" = fail ]; then
  echo 'boot loader update failed' >&2
  exit 1
fi
"#;

const SYSTEMCTL: &str = r#"#!/bin/sh
root=${0%/bin/*}
printf 'systemctl %s\n' "$*" >> "$root/calls"
"#;

const SYSTEMD_RUN: &str = r#"#!/bin/sh
root=${0%/bin/*}
printf 'systemd-run %s\n' "$*" >> "$root/calls"
while [ "${1#--}" != "$1" ]; do shift; done
exec "$@"
"#;

const SUDO: &str = r#"#!/bin/sh
root=${0%/bin/*}
printf 'sudo %s %s %s\n' "$1" "$2" "$3" >> "$root/calls"
"#;

const MOUNTINFO: &str = "\
35 1 0:30 / /mnt/limanix ro,relatime - virtiofs mount0 ro
36 1 0:31 / /home/dev rw,relatime - virtiofs mount1 rw
";

fn priority_tool(name: &str) -> String {
    format!(
        r#"#!/bin/sh
root=$(@dirname@ "$(@dirname@ "$0")")
printf '{name} %s\n' "$*" >> "$root/calls"
shift 2
exec "$@"
"#
    )
}

fn usage(free_percent: u64) -> DiskUsage {
    DiskUsage {
        bytes: 1000 << 20,
        free_bytes: (free_percent * 10) << 20,
        available_bytes: (free_percent * 10) << 20,
        inodes: 1000,
        free_inodes: 500,
    }
}

struct Guest {
    root: tempfile::TempDir,
    runtime: Runtime,
    stop: Option<oneshot::Sender<()>>,
    served: Option<JoinHandle<Result<(), lmxd::Error>>>,
}

impl Guest {
    fn new(before: DiskUsage, after: DiskUsage) -> Self {
        Self::start(before, after, None, None)
    }

    fn observed() -> Self {
        let observer = ObserverSchedule {
            first: Duration::ZERO,
            every: Duration::from_millis(200),
            retry: Duration::from_secs(3600),
        };
        Self::start(usage(50), usage(50), None, Some(observer))
    }

    fn with_guard(before: DiskUsage, after: DiskUsage) -> Self {
        let guard = GuardSchedule {
            first: Duration::ZERO,
            every: Duration::from_secs(3600),
        };
        Self::start(before, after, Some(guard), None)
    }

    fn start(
        before: DiskUsage,
        after: DiskUsage,
        guard: Option<GuardSchedule>,
        observer: Option<ObserverSchedule>,
    ) -> Self {
        let root = tempfile::tempdir().expect("temporary guest root");
        let path = |relative: &str| root.path().join(relative);
        fs::write(path("disk.json"), json!(before).to_string()).expect("write the disk");
        fs::write(path("disk-after.json"), json!(after).to_string()).expect("write the disk");
        fs::create_dir_all(path("bin")).expect("create bin");
        fs::create_dir_all(path("nix/store")).expect("create the store");
        fs::create_dir_all(path("run/lmx")).expect("create the socket directory");
        fs::create_dir_all(path("etc/lmx")).expect("create the configuration directory");
        for (tool, script) in [
            ("nix-store", NIX_STORE.to_owned()),
            ("nice", priority_tool("nice")),
            ("ionice", priority_tool("ionice")),
            ("nixos-rebuild", NIXOS_REBUILD.to_owned()),
            ("nix-env", NIX_ENV.to_owned()),
            ("systemctl", SYSTEMCTL.to_owned()),
            ("sudo", SUDO.to_owned()),
            ("systemd-run", SYSTEMD_RUN.to_owned()),
        ] {
            executable(&path(&format!("bin/{tool}")), &script);
        }
        let gid = fs::metadata(root.path()).expect("tree metadata").gid();

        let config = json!({
            "schema": 1,
            "vm": {"name": "dev-box", "arch": "arm64", "system": "NixOS 26.05"},
            "generation": "0123456789ab",
            "user": {"name": "dev", "home": "/home/dev", "uid": 501, "gid": gid},
            "modules": [],
            "disk": {"collect_percent": 20, "minimum_percent": 10},
            "health": {"units": ["sshd.service"]},
            "network": {"ports": {"tcp": [8080], "udp": []}},
            "theme": {"name": "catppuccin-mocha", "palette": {}},
            "session": {"command": null, "providers": []},
            "tools": {
                "ip": path("bin/ip"),
                "systemctl": path("bin/systemctl"),
                "nix_store": path("bin/nix-store"),
                "nice": path("bin/nice"),
                "ionice": path("bin/ionice"),
                "grep": host_tool("grep"),
                "nixos_rebuild": path("bin/nixos-rebuild"),
                "nix_env": path("bin/nix-env"),
                "sudo": path("bin/sudo"),
                "bash": path("bin/bash"),
                "systemd_run": path("bin/systemd-run"),
                "journalctl": path("bin/journalctl")
            }
        });
        fs::write(path("etc/lmx/config.json"), config.to_string())
            .expect("write the configuration");
        let config = Config::from_json(config.to_string().as_bytes()).expect("valid configuration");

        let disk = path("disk.json");
        let usage: UsageSource = Arc::new(move || {
            let data = fs::read(&disk).map_err(|error| error.to_string())?;
            serde_json::from_slice(&data).map_err(|error| error.to_string())
        });
        let runtime = Runtime::new().expect("runtime");
        let daemon = runtime
            .block_on(Daemon::start(Options {
                config,
                usage,
                guard,
                observer,
                root: root.path().to_path_buf(),
            }))
            .expect("lmxd starts");
        let listener = {
            let _runtime = runtime.enter();
            UnixListener::bind(path("run/lmx/lmx.sock")).expect("bind the socket")
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let served = runtime.spawn(daemon.serve(listener, async {
            let _ = stopped.await;
        }));
        Self {
            root,
            runtime,
            stop: Some(stop),
            served: Some(served),
        }
    }

    fn lmx(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_lmx"));
        command
            .args(args)
            .env("LMX_SYSTEM_ROOT", self.root.path())
            .env("LMX_CONFIG", self.path("etc/lmx/config.json"))
            .env("PATH", self.path("empty"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn operations(&self) -> Vec<Value> {
        let output = self
            .lmx(&["op", "--json"])
            .output()
            .expect("list operations");
        assert!(output.status.success(), "{output:?}");
        let list = answer(&output);
        assert_eq!(list["contract"], 1);
        assert_eq!(list["ok"], true);
        list["data"]["operations"]
            .as_array()
            .expect("operations")
            .clone()
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().expect("file has a parent")).expect("create parent");
        fs::write(path, content).expect("write file");
    }

    fn mount(&self, desired: &str, built: &str, booted: &str, kept: usize) {
        let marker = |generation: &str| json!({"generation": generation}).to_string();
        self.write(
            &format!("mnt/limanix/{desired}/flake/runtime.json"),
            &marker(desired),
        );
        self.write(
            &format!("mnt/limanix/{desired}/environment"),
            "HTTP_PROXY=\"http://proxy:3128\"\n",
        );
        self.write(
            &format!("mnt/limanix/{desired}/environment.sh"),
            "export HTTP_PROXY=\"http://proxy:3128\"\n",
        );
        self.write(
            "nix/var/nix/profiles/system/etc/lmx/config.json",
            &marker(built),
        );
        executable(
            &self.path("nix/var/nix/profiles/system/bin/switch-to-configuration"),
            SWITCH_TO_CONFIGURATION,
        );
        for number in 1..=kept {
            self.write(&format!("nix/var/nix/profiles/system-{number}-link"), "");
        }
        self.write("run/booted-system/etc/lmx/config.json", &marker(booted));
        self.write("proc/self/mountinfo", MOUNTINFO);
        self.select(desired);
    }

    fn select(&self, generation: &str) {
        std::os::unix::fs::symlink(generation, self.path("mnt/limanix/current.new"))
            .expect("select the generation");
        fs::rename(
            self.path("mnt/limanix/current.new"),
            self.path("mnt/limanix/current"),
        )
        .expect("publish the selection");
    }

    fn wait_for_call(&self, prefix: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.calls().iter().any(|call| call.starts_with(prefix)) {
            assert!(
                Instant::now() < deadline,
                "no {prefix} in {:?}",
                self.calls()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.path("calls"))
            .unwrap_or_default()
            .lines()
            .map(ToOwned::to_owned)
            .collect()
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(served) = self.served.take() {
            let _ = self.runtime.block_on(served);
        }
    }
}

fn host_tool(name: &str) -> String {
    env::var_os("PATH")
        .iter()
        .flat_map(env::split_paths)
        .map(|directory| directory.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{name} is not in PATH"))
        .display()
        .to_string()
}

fn host_tools(script: &str) -> String {
    ["cat", "cp", "dirname", "rm", "sleep"]
        .into_iter()
        .fold(script.to_owned(), |script, name| {
            script.replace(&format!("@{name}@"), &host_tool(name))
        })
}

fn executable(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().expect("script has a parent")).expect("create parent");
    fs::write(path, host_tools(script)).expect("write a script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make it executable");
}

fn json_lines(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect()
}

fn answer(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "standard output is one JSON answer ({error}): {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn concurrent_reserves_share_one_collection() {
    let guest = Guest::new(usage(15), usage(30));
    guest.write("hold-collection", "");
    let first = guest
        .lmx(&["store", "reserve", "--json"])
        .spawn()
        .expect("run lmx");
    let second = guest
        .lmx(&["store", "reserve", "--json"])
        .spawn()
        .expect("run lmx");

    guest.wait_for_call("--gc --quiet");
    let active = guest.operations();
    assert_eq!(active.len(), 1, "{active:?}");
    assert_eq!(active[0]["kind"], "StoreCollect");
    let id = active[0]["run_id"].as_str().expect("collection ID");
    fs::remove_file(guest.path("hold-collection")).expect("release collection");
    for child in [first, second] {
        let output = child.wait_with_output().expect("wait for lmx");
        assert!(output.status.success(), "{output:?}");
        let answer = answer(&output);
        assert_eq!(answer["ok"], true);
        assert_eq!(answer["data"]["collected"], true);
        assert_eq!(answer["data"]["freed_bytes"], 150 << 20);
        assert_eq!(answer["data"]["after"]["free_bytes"], 300 << 20);
    }
    let watch = guest
        .lmx(&["op", "watch", id, "--json"])
        .output()
        .expect("watch collection");
    assert!(watch.status.success(), "{watch:?}");
    let result = json_lines(&watch);
    let last = result.last().expect("collection outcome");
    assert_eq!(last["data"]["run_id"], id);
    assert_eq!(last["data"]["state"], "success");
    assert!(guest.operations().is_empty());
    assert_eq!(guest.calls(), ["--gc --quiet"]);
}

#[test]
fn a_disk_that_stays_low_is_reported_with_its_roots() {
    let guest = Guest::new(usage(5), usage(8));
    let output = guest
        .lmx(&["store", "reserve", "--json"])
        .output()
        .expect("run lmx");

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let answer = answer(&output);
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["error"]["code"], "disk.low");
    assert_eq!(answer["error"]["details"]["freed_bytes"], 30 << 20);
    let deadline = Instant::now() + Duration::from_secs(10);
    while guest.calls().len() < 2 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(guest.calls(), ["--gc --quiet", "--gc --print-roots"]);
}

#[test]
fn the_guard_collects_at_idle_priority() {
    let guest = Guest::with_guard(usage(15), usage(30));
    let deadline = Instant::now() + Duration::from_secs(10);
    while guest.calls().len() < 3 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }

    let nix_store = guest.path("bin/nix-store").display().to_string();
    let ionice = guest.path("bin/ionice").display().to_string();
    assert_eq!(
        guest.calls(),
        [
            format!("nice -n 19 {ionice} -c 3 {nix_store} --gc --quiet"),
            format!("ionice -c 3 {nix_store} --gc --quiet"),
            "--gc --quiet".to_owned(),
        ]
    );
}

#[test]
fn status_includes_the_owner_when_lmxd_runs() {
    let guest = Guest::new(usage(5), usage(5));
    let output = guest.lmx(&["status", "--json"]).output().expect("run lmx");
    assert!(output.status.success(), "{output:?}");

    let owner = &answer(&output)["data"]["owner"];
    assert_eq!(owner["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(owner["conditions"][0]["type"], "DiskLow");
    assert_eq!(owner["operations"], json!([]));
    assert!(
        !guest.calls().iter().any(|call| call.contains("--gc")),
        "status collects nothing"
    );
}

#[test]
fn an_apply_builds_with_the_candidate_environment_then_installs_it() {
    let guest = Guest::new(usage(50), usage(50));
    guest.mount("g2", "g1", "g1", 1);
    guest.select("g1");
    guest.write(
        "etc/limanix/environment",
        "HTTP_PROXY=\"http://old:3128\"\n",
    );
    let output = guest
        .lmx(&["apply", "-g", "g2", "--follow", "--json"])
        .output()
        .expect("run lmx");
    assert!(output.status.success(), "{output:?}");

    let lines = json_lines(&output);
    let (envelope, events) = lines.split_last().expect("an answer");
    assert_eq!(
        envelope,
        &json!({"contract": 1, "ok": true, "data": {"generation": "g2", "state": "restart_required"}})
    );
    let phases: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "phase")
        .map(|event| &event["phase"])
        .collect();
    assert_eq!(phases, ["reserve", "build", "environment"]);
    for (stream, line) in [
        ("stderr", "building the system configuration..."),
        ("stdout", "HTTP_PROXY=http://proxy:3128"),
    ] {
        let event = json!({"event": "output", "stream": stream, "line": line});
        assert!(events.contains(&event), "{event} missing from {events:?}");
    }
    let environment = guest.path("etc/limanix/environment");
    assert_eq!(
        fs::read_to_string(&environment).expect("installed"),
        "HTTP_PROXY=\"http://proxy:3128\"\n"
    );
    assert_eq!(
        fs::metadata(&environment).expect("installed").mode() & 0o777,
        0o640
    );

    guest.select("g2");
    let status = guest.lmx(&["status", "--json"]).output().expect("run lmx");
    assert_eq!(
        answer(&status)["data"]["owner"]["conditions"][0]["type"],
        "RestartRequired"
    );
    let other = guest
        .lmx(&["apply", "-g", "g3", "--json"])
        .output()
        .expect("run lmx");
    assert_eq!(other.status.code(), Some(1), "{other:?}");
    assert_eq!(
        answer(&other)["error"]["details"],
        json!({"requested": "g3", "mounted": null})
    );
}

#[test]
fn a_failed_build_reports_its_exit_status() {
    let guest = Guest::new(usage(50), usage(50));
    guest.mount("g2", "g1", "g1", 1);
    guest.write("etc/limanix/environment", "OLD=\"1\"\n");
    guest.write("etc/limanix/environment.sh", "export OLD=\"1\"\n");
    guest.write("build", "fail");
    let output = guest
        .lmx(&["apply", "-g", "g2", "--follow", "--json"])
        .output()
        .expect("run lmx");

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let lines = json_lines(&output);
    let envelope = lines.last().expect("an answer");
    assert_eq!(envelope["error"]["code"], "apply.build_failed");
    assert_eq!(envelope["error"]["details"], json!({"exit_code": 1}));
    assert!(lines.contains(&json!({
        "event": "output",
        "stream": "stderr",
        "line": "error: builder for 'system.drv' failed"
    })));
    assert_eq!(
        fs::read_to_string(guest.path("etc/limanix/environment")).expect("old environment"),
        "OLD=\"1\"\n"
    );
    assert_eq!(
        fs::read_to_string(guest.path("etc/limanix/environment.sh"))
            .expect("old shell environment"),
        "export OLD=\"1\"\n"
    );
    assert!(!lines.contains(&json!({"event": "phase", "phase": "environment"})));
}

#[test]
fn a_build_distinguishes_truncated_lines_from_omitted_lines() {
    let guest = Guest::new(usage(50), usage(50));
    guest.mount("g2", "g1", "g1", 1);
    executable(
        &guest.path("bin/nixos-rebuild"),
        r#"#!/bin/sh
printf 'No space left on device %17000s\n' x
printf '%65537s\n' x
printf 'done\n' >&2
exit 17
"#,
    );
    let output = guest
        .lmx(&["apply", "-g", "g2", "--follow", "--json"])
        .output()
        .expect("run lmx");

    assert_eq!(output.status.code(), Some(1));
    let lines = json_lines(&output);
    let (envelope, events) = lines.split_last().expect("an answer");
    assert!(events.contains(&json!({
        "event": "output",
        "stream": "stdout",
        "line": format!("{:<4096}", "No space left on device"),
        "truncated": true
    })));
    assert!(events.contains(&json!({"event": "output", "stream": "stderr", "line": "done"})));
    assert!(events.contains(&json!({"event": "lagged", "skipped": 1})));
    assert_eq!(events.iter().filter(|e| e["event"] == "output").count(), 2);
    assert_eq!(envelope["error"]["code"], "apply.build_failed");
    assert_eq!(
        envelope["error"]["details"],
        json!({"exit_code": 17, "disk": usage(50)})
    );
}

#[test]
fn unknown_operation_queries_do_not_start_work() {
    let guest = Guest::new(usage(5), usage(5));
    for action in ["show", "watch"] {
        let output = guest
            .lmx(&["op", action, "0123456789abcdef0123456789abcdef", "--json"])
            .output()
            .expect("query an unknown operation");
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let error = answer(&output);
        assert_eq!(error["ok"], false);
        assert_eq!(error["error"]["code"], "operation.not_found");
    }
    assert!(guest.operations().is_empty());
    assert!(guest.calls().is_empty());
}

#[test]
fn an_apply_covers_reservation_and_an_environment_failure_after_a_successful_build() {
    let guest = Guest::new(usage(15), usage(30));
    guest.mount("g2", "g1", "g1", 1);
    guest.write("hold-collection", "");
    guest.write(
        "etc/limanix",
        "a file where the environment directory should be",
    );
    let started = guest
        .lmx(&["apply", "-g", "g2", "--json"])
        .output()
        .expect("start a detached apply");
    assert!(started.status.success(), "{started:?}");
    guest.wait_for_call("--gc --quiet");
    let active = guest.operations();
    assert_eq!(active.len(), 2, "{active:?}");
    let apply = active
        .iter()
        .find(|run| run["kind"] == "SystemApply")
        .expect("the apply is visible during reserve");
    let id = apply["run_id"].as_str().expect("apply ID");
    assert_eq!(apply["step"], "reserve");
    assert!(
        active
            .iter()
            .any(|run| run["kind"] == "StoreCollect" && run["run_id"] != id)
    );

    fs::remove_file(guest.path("hold-collection")).expect("release collection");
    let output = guest
        .lmx(&["op", "watch", id, "--json"])
        .output()
        .expect("watch the apply");
    assert!(output.status.success(), "{output:?}");
    let lines = json_lines(&output);
    let outcome = lines.last().expect("apply outcome");
    assert_eq!(outcome["ok"], true);
    assert_eq!(outcome["data"]["run_id"], id);
    assert_eq!(outcome["data"]["state"], "failed");
    assert_eq!(outcome["data"]["step"], "environment");
    assert_eq!(outcome["data"]["error_code"], "apply.environment_failed");
    assert!(guest.operations().is_empty());
}

#[test]
fn watching_a_build_shares_its_outcome_and_only_root_can_request_output() {
    let guest = Guest::new(usage(50), usage(50));
    guest.mount("g2", "g1", "g1", 1);
    // Hold the process until both watchers have answered. Bound the wait even if a watcher
    // fails to send its initial snapshot.
    executable(
        &guest.path("bin/nixos-rebuild"),
        r#"#!/bin/sh
root=${0%/bin/*}
echo nixos-rebuild >> "$root/calls"
i=0
while [ ! -e "$root/release" ]; do
  i=$((i+1))
  [ "$i" -lt 300 ] || exit 99
  @sleep@ 0.1
done
echo "HTTP_PROXY=$HTTP_PROXY"
exit 17
"#,
    );
    let apply = guest
        .lmx(&["apply", "-g", "g2", "--json"])
        .output()
        .expect("start a detached apply");
    assert!(apply.status.success(), "{apply:?}");
    guest.wait_for_call("nixos-rebuild");
    let active = guest.operations();
    assert_eq!(active.len(), 1);
    let id = active[0]["run_id"].as_str().expect("apply ID");
    assert!(lmx_model::valid_run_id(id));
    let show = || {
        let output = guest
            .lmx(&["op", "show", id, "--json"])
            .output()
            .expect("show the apply");
        assert!(output.status.success(), "{output:?}");
        answer(&output)["data"].clone()
    };
    let running = show();
    assert_eq!(running["run_id"], id);
    assert_eq!(running["kind"], "SystemApply");
    assert_eq!(running["task"], "system-apply-1");
    assert_eq!(running["state"], "running");
    assert_eq!(running["step"], "build");
    assert_eq!(running["generation"], "g2");
    assert!(running["started_at"].as_u64().is_some_and(|time| time > 0));

    let root = rustix::process::geteuid().is_root();
    let watch = |with_output| {
        let mut command = guest.lmx(&["op", "watch", id, "--json"]);
        if with_output {
            command.arg("--output");
        }
        let mut child = command.spawn().expect("watch the build");
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().expect("watch stdout"))
            .read_line(&mut line)
            .expect("first watch response");
        let first: Value = serde_json::from_str(&line).expect("JSON watch response");
        if with_output && !root {
            assert_eq!(first["ok"], false);
            assert_eq!(first["error"]["code"], "permission.denied");
        } else {
            assert_eq!(first["event"], "snapshot");
            assert_eq!(first["operation"]["run_id"], id);
            assert_eq!(first["operation"]["step"], "build");
        }
        child
    };
    let plain = watch(false);
    let privileged = watch(true);
    guest.write("release", "");
    let output = plain.wait_with_output().expect("finish watching");
    assert!(output.status.success(), "{output:?}");
    let lines = json_lines(&output);
    let (last, events) = lines.split_last().expect("watch outcome");
    assert!(events.iter().all(|event| event["event"] == "snapshot"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("HTTP_PROXY"));
    assert_eq!(last["contract"], 1);
    assert_eq!(last["ok"], true);
    let failed = &last["data"];
    assert_eq!(failed["run_id"], id);
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["error_code"], "apply.build_failed");
    assert_eq!(failed["exit_code"], 17);
    assert_eq!(failed["started_at"], running["started_at"]);
    assert!(failed["duration_ms"].as_u64().unwrap() >= running["duration_ms"].as_u64().unwrap());

    let output = privileged
        .wait_with_output()
        .expect("finish watching with output");
    if root {
        assert!(output.status.success(), "{output:?}");
        let lines = json_lines(&output);
        assert!(lines.contains(&json!({
            "event": "output", "stream": "stdout", "line": "HTTP_PROXY=http://proxy:3128"
        })));
        assert_eq!(lines.last(), Some(last));
    } else {
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
    }
    assert_eq!(show(), *failed);
    assert!(guest.operations().is_empty());
    assert_eq!(guest.calls(), ["nixos-rebuild"]);
}

#[test]
fn a_cancel_stops_the_build_and_its_followers() {
    let guest = Guest::new(usage(50), usage(50));
    guest.mount("g2", "g1", "g1", 1);
    guest.write("build", "hang");
    let follower = guest
        .lmx(&["apply", "-g", "g2", "--follow", "--json"])
        .spawn()
        .expect("run lmx");
    guest.wait_for_call("nixos-rebuild");

    let active = guest.operations();
    assert_eq!(active.len(), 1);
    let id = active[0]["run_id"].as_str().expect("apply ID");
    let joined = guest
        .lmx(&["apply", "-g", "g2", "--json"])
        .output()
        .expect("join apply");
    assert_eq!(answer(&joined)["data"]["state"], "running");
    let active = guest.operations();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0]["run_id"], id);
    let status = guest
        .lmx(&["status", "--json"])
        .output()
        .expect("query active build");
    let owner = &answer(&status)["data"]["owner"];
    let operations = owner["operations"].as_array().expect("active operations");
    assert_eq!(operations.len(), 1);
    assert_eq!(operations[0]["task"], "system-apply-1");
    assert_eq!(operations[0]["kind"], "SystemApply");
    assert_eq!(operations[0]["phase"], "running");
    assert!(operations[0]["created_at"].as_u64().unwrap() > 0);
    assert_eq!(
        guest
            .calls()
            .iter()
            .filter(|call| call.starts_with("nixos-rebuild"))
            .count(),
        1
    );

    let cancel = guest
        .lmx(&["apply", "cancel", "-g", "g2", "--json"])
        .output()
        .expect("run lmx");
    assert!(cancel.status.success(), "{cancel:?}");
    assert_eq!(answer(&cancel)["data"], json!({"cancelled": true}));

    let output = follower.wait_with_output().expect("wait for lmx");
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let lines = json_lines(&output);
    assert_eq!(
        lines.last().expect("an answer")["error"]["code"],
        "apply.cancelled"
    );
    let watched = guest
        .lmx(&["op", "watch", id, "--json"])
        .output()
        .expect("watch a finished apply");
    assert!(watched.status.success(), "{watched:?}");
    let outcome = answer(&watched);
    assert_eq!(outcome["ok"], true);
    assert_eq!(outcome["data"]["run_id"], id);
    assert_eq!(outcome["data"]["state"], "cancelled");
    assert_eq!(outcome["data"]["error_code"], "apply.cancelled");
    assert!(guest.operations().is_empty());
    let again = guest
        .lmx(&["apply", "cancel", "-g", "g2", "--json"])
        .output()
        .expect("run lmx");
    assert_eq!(answer(&again)["data"], json!({"cancelled": false}));
}

#[test]
fn a_healthy_booted_generation_is_finalized_and_converges() {
    let guest = Guest::observed();
    guest.mount("g1", "g1", "g1", 2);
    let output = guest
        .lmx(&[
            "status",
            "--wait",
            "converged",
            "-g",
            "g1",
            "--timeout",
            "60s",
            "--json",
        ])
        .output()
        .expect("run lmx");
    assert!(output.status.success(), "{output:?}");

    let conditions = &answer(&output)["data"]["owner"]["conditions"];
    assert_eq!(conditions[0]["type"], "Converged", "{conditions}");
    assert!(!guest.path("nix/var/nix/profiles/system-1-link").exists());
    let profile = guest
        .path("nix/var/nix/profiles/system")
        .display()
        .to_string();
    let calls = guest.calls();
    for call in [
        "systemctl is-active --quiet -- sshd.service".to_owned(),
        "sudo --set-home --user dev".to_owned(),
        format!("nix-env --profile {profile} --delete-generations old"),
        format!(
            "systemd-run --collect --no-ask-password --pipe --quiet --service-type=exec \
             --unit=nixos-rebuild-switch-to-configuration --wait {profile}/bin/switch-to-configuration boot"
        ),
        "switch-to-configuration boot".to_owned(),
    ] {
        assert!(calls.contains(&call), "{call} missing from {calls:?}");
    }
}

#[test]
fn a_failed_finalize_ends_the_wait_at_once() {
    let guest = Guest::observed();
    guest.write("finalize", "fail");
    guest.mount("g1", "g1", "g1", 2);
    let started = Instant::now();
    let output = guest
        .lmx(&[
            "status",
            "--wait",
            "converged",
            "-g",
            "g1",
            "--timeout",
            "60s",
            "--json",
        ])
        .output()
        .expect("run lmx");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the wait ended well before its timeout"
    );
    let error = &answer(&output)["error"];
    assert_eq!(error["code"], "finalize.failed", "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("boot loader update failed")),
        "{error}"
    );
    assert_eq!(
        error["details"]["conditions"][0]["type"], "FinalizeFailed",
        "{error}"
    );

    let status = guest.lmx(&["status", "--json"]).output().expect("run lmx");
    let conditions = &answer(&status)["data"]["owner"]["conditions"];
    assert_eq!(conditions[0]["type"], "FinalizeFailed", "{conditions}");
}

#[test]
fn doctor_and_the_short_status_follow_the_conditions_of_lmxd() {
    let guest = Guest::new(usage(50), usage(50));
    guest.mount("g2", "g2", "g1", 1);
    let output = guest.lmx(&["doctor", "--json"]).output().expect("run lmx");
    assert!(output.status.success(), "warnings do not fail: {output:?}");
    let checks = &answer(&output)["data"]["checks"];
    assert_eq!(checks[1]["status"], "ok", "{checks}");
    assert_eq!(
        checks[2],
        json!({
            "check": "generations",
            "status": "warning",
            "message": "Generation g2 is built; restart the VM to boot it.",
            "hint": "Restart the VM from the Mac; limanix update does it."
        })
    );

    let short = guest.lmx(&["status", "--short"]).output().expect("run lmx");
    assert!(short.status.success(), "{short:?}");
    assert_eq!(String::from_utf8_lossy(&short.stdout), "restart\n");
}
