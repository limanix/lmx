//! Command-line contract of the `lmx` binary, run against a prepared guest tree.

use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{self, Command, Output, Stdio},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

struct Tools {
    ip: PathBuf,
    systemctl: PathBuf,
    journalctl: PathBuf,
}

fn tools() -> &'static Tools {
    static TOOLS: OnceLock<Tools> = OnceLock::new();
    TOOLS.get_or_init(|| {
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fake-tools");
        Tools {
            ip: fake_tool(
                &directory,
                "ip",
                r#"[{"ifname":"enp0s1","address":"52:55:55:aa:bb:cc","addr_info":[{"family":"inet","scope":"global","local":"192.0.2.10"}]}]"#,
            ),
            systemctl: fake_tool(
                &directory,
                "systemctl",
                "limanix-store-guard.service loaded failed failed Guard",
            ),
            journalctl: fake_script(
                &directory,
                "journalctl",
                &format!(
                    "#!/bin/sh\n\
                     case \"$*\" in\n\
                     \x20 '') ;;\n\
                     \x20 *'-b0 _UID=0 LMX_KIND=SystemApply') printf '%s\\n' '{JOURNAL}' ;;\n\
                     \x20 *) echo 'No journal files were opened due to insufficient permissions.' >&2; exit 1 ;;\n\
                     esac\n"
                ),
            ),
        }
    })
}

fn fake_tool(directory: &Path, name: &str, output: &str) -> PathBuf {
    assert!(!output.contains('\''), "tool output is single-quoted");
    fake_script(
        directory,
        name,
        &format!("#!/bin/sh\nprintf '%s\\n' '{output}'\n"),
    )
}

fn fake_script(directory: &Path, name: &str, script: &str) -> PathBuf {
    let path = directory.join(name);
    let current = fs::read_to_string(&path).ok().as_deref() == Some(script)
        && fs::metadata(&path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0);
    if !current {
        let staged = directory.join(format!(".{name}.{}", process::id()));
        fs::create_dir_all(directory).expect("create the tool directory");
        fs::write(&staged, script).expect("write the tool");
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
            .expect("make the tool executable");
        fs::rename(&staged, &path).expect("install the tool");
    }
    let first_run = Command::new(&path).output().expect("run the tool");
    assert!(first_run.status.success(), "{name} runs");
    path
}

const JOURNAL: &str = concat!(
    r#"{"MESSAGE":"applying generation 0123456789aa","LMX_TASK":"system-apply-1","LMX_GENERATION":"0123456789aa","_PID":"812","__REALTIME_TIMESTAMP":"1791364000000000"}"#,
    "\n",
    r#"{"MESSAGE":"applying generation 0123456789ab","LMX_TASK":"system-apply-2","LMX_GENERATION":"0123456789ab","_PID":"812","__REALTIME_TIMESTAMP":"1791364323000000"}"#,
    "\n",
    r#"{"MESSAGE":"building the system configuration...","LMX_TASK":"system-apply-2","_PID":"812","__REALTIME_TIMESTAMP":"1791364324000000"}"#,
);

const TCP: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4242 1 0 100 0 0 10 0
";

const EMPTY_UDP: &str = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops
";

const MOUNTINFO: &str = "\
22 1 254:1 / / rw,relatime shared:1 - ext4 /dev/vda1 rw
40 22 0:38 / /home/dev rw,relatime shared:20 - virtiofs mount0 rw
41 22 0:39 / /mnt/limanix ro,relatime shared:21 - virtiofs mount1 ro
";

struct Guest {
    root: tempfile::TempDir,
}

impl Guest {
    fn new() -> Self {
        let guest = Self {
            root: tempfile::tempdir().expect("temporary guest root"),
        };
        guest.write("nix/store/.keep", "");
        guest.write(
            "mnt/limanix/current/flake/runtime.json",
            r#"{"generation": "0123456789ab"}"#,
        );
        guest.write(
            "nix/var/nix/profiles/system/etc/lmx/config.json",
            r#"{"generation": "0123456789ab"}"#,
        );
        guest.write(
            "run/booted-system/etc/lmx/config.json",
            r#"{"generation": "ba9876543210"}"#,
        );
        guest.write("proc/self/mountinfo", MOUNTINFO);
        guest.write(
            "proc/meminfo",
            "MemTotal:        7969124 kB\nMemFree:         5123456 kB\n",
        );
        let tools = tools();
        let config = json!({
            "schema": 1,
            "vm": {"name": "dev-box", "arch": "arm64", "system": "NixOS 26.05"},
            "generation": "ba9876543210",
            "user": {"name": "dev", "home": "/home/dev", "uid": 501, "gid": 100},
            "modules": [],
            "disk": {"collect_percent": 20, "minimum_percent": 10},
            "health": {"units": ["sshd.service"]},
            "network": {"ports": {"tcp": [8080], "udp": []}},
            "theme": {"name": "catppuccin-mocha", "palette": {}},
            "session": {"command": null, "providers": []},
            "tools": {
                "ip": tools.ip,
                "systemctl": tools.systemctl,
                "nix_store": "/run/current-system/sw/bin/nix-store",
                "nice": "/run/current-system/sw/bin/nice",
                "ionice": "/run/current-system/sw/bin/ionice",
                "grep": "/run/current-system/sw/bin/grep",
                "nixos_rebuild": "/run/current-system/sw/bin/nixos-rebuild",
                "nix_env": "/run/current-system/sw/bin/nix-env",
                "sudo": "/run/wrappers/bin/sudo",
                "bash": "/run/current-system/sw/bin/bash",
                "systemd_run": "/run/current-system/sw/bin/systemd-run",
                "journalctl": tools.journalctl
            }
        });
        guest.write("etc/lmx/config.json", &config.to_string());
        let help = json!({
            "schema": 1,
            "topics": {
                "python": {
                    "title": "Python 3.12.14",
                    "summary": "Python 3 with venv, virtualenv, and the Pyright language server.",
                    "commands": ["python", "virtualenv", "pyright", "python-3.12"],
                    "tips": [{"label": "New venv", "text": "python -m venv .venv"}],
                    "guide": "https://limanix.dev/categories/nixos/modules/python/README.html"
                }
            }
        });
        guest.write("etc/lmx/help.json", &help.to_string());
        guest
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.root.path().join(relative);
        fs::create_dir_all(path.parent().expect("file has a parent")).expect("create parent");
        fs::write(path, content).expect("write file");
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    fn script(&self, relative: &str, body: &str) -> PathBuf {
        let path = self.root.path().join(relative);
        self.write(relative, &format!("#!/bin/sh\n{body}"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("make script executable");
        path
    }

    fn set_session(&self, session: Value) {
        self.configure(|config| config["session"] = session);
    }

    fn configure(&self, change: impl FnOnce(&mut Value)) {
        let mut config: Value =
            serde_json::from_slice(&fs::read(self.config()).expect("read configuration"))
                .expect("configuration JSON");
        change(&mut config);
        self.write("etc/lmx/config.json", &config.to_string());
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("etc/lmx/config.json")
    }

    fn command(&self, args: &[&str], config: &Path) -> Command {
        self.command_as(env!("CARGO_BIN_EXE_lmx"), args, config)
    }

    fn alias(&self, name: &str, args: &[&str]) -> Command {
        let link = self.root.path().join("aliases").join(name);
        if !link.exists() {
            fs::create_dir_all(link.parent().expect("link has a parent")).expect("create aliases");
            symlink(env!("CARGO_BIN_EXE_lmx"), &link).expect("link the binary");
        }
        self.command_as(link, args, &self.config())
    }

    fn command_as(&self, program: impl AsRef<Path>, args: &[&str], config: &Path) -> Command {
        let mut command = Command::new(program.as_ref());
        command
            .args(args)
            .env("LMX_SYSTEM_ROOT", self.root.path())
            .env("LMX_CONFIG", config)
            .env("PATH", self.root.path().join("empty"))
            .env("LMX_TTY_IN", self.path("no-terminal"))
            .env("LMX_TTY_OUT", self.path("no-terminal"))
            .env_remove("TMUX")
            .env_remove("LMX_PASTE_TIMEOUT");
        command
    }

    fn lmx(&self, args: &[&str], config: &Path) -> Output {
        self.command(args, config).output().expect("run lmx")
    }
}

fn answer(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "lmx failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = output
        .stdout
        .strip_suffix(b"\n")
        .expect("the answer ends with a newline");
    assert!(!line.contains(&b'\n'), "the answer is a single line");
    serde_json::from_slice(line).expect("standard output is one JSON answer")
}

fn dotfiles_guest() -> (Guest, u32) {
    let guest = Guest::new();
    let uid = fs::metadata(guest.root.path())
        .expect("tree metadata")
        .uid();
    guest.configure(|config| {
        config["dotfiles"] = json!(guest.path("mnt/dotfiles"));
        config["user"]["home"] = json!(guest.path("home/dev"));
        config["user"]["uid"] = json!(uid);
    });
    guest.write(
        "proc/self/mountinfo",
        &format!(
            "{MOUNTINFO}42 22 0:40 / {} rw,relatime shared:22 - virtiofs mount2 rw\n",
            guest.path("mnt/dotfiles").display()
        ),
    );
    for (name, content) in [
        (".zshrc", "zsh"),
        (".tmux.conf", "tmux"),
        (".gitconfig", "git"),
        (".git/HEAD", "ref: refs/heads/main"),
        (".DS_Store", ""),
        ("README.md", "my dotfiles"),
        (".config/nvim/init.lua", "-- nvim"),
        (".config/starship.toml", "# starship"),
    ] {
        guest.write(&format!("mnt/dotfiles/{name}"), content);
    }
    guest.write("home/dev/.gitconfig", "guest");
    symlink(
        guest.path("mnt/dotfiles/.vimrc"),
        guest.path("home/dev/.vimrc"),
    )
    .expect("link an entry that is gone");
    (guest, uid)
}

fn fake_tmux(guest: &Guest, answers: bool) -> PathBuf {
    let state = guest.path("tmux");
    fs::create_dir_all(&state).expect("create the tmux state");
    let state = state.display();
    let refresh = if answers {
        format!(": > {state}/refreshed")
    } else {
        ":".to_owned()
    };
    guest.script(
        "bin/tmux",
        &format!(
            r#"printf '%s\n' "$*" >> {state}/calls
case "$1" in
  load-buffer) while IFS= read -r line || [ -n "$line" ]; do printf '%s' "$line"; done > {state}/buffer ;;
  list-buffers) if [ -e {state}/refreshed ]; then echo '2 buffer1'; else echo '1 buffer0'; fi ;;
  refresh-client) {refresh} ;;
  save-buffer) printf '%s' pasted ;;
esac
"#
        ),
    );
    guest.path("bin")
}

fn in_tmux<'a>(command: &'a mut Command, bin: &Path) -> &'a mut Command {
    command
        .env("TMUX", "/tmp/tmux-501/default,1,0")
        .env("PATH", bin)
}

fn run_with_input(command: &mut Command, input: &[u8]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the command");
    child
        .stdin
        .take()
        .expect("standard input")
        .write_all(input)
        .expect("write standard input");
    child.wait_with_output().expect("wait for the command")
}

#[test]
fn status_json_answers_the_host_contract() {
    let guest = Guest::new();
    let answer = answer(&guest.lmx(&["status", "--json"], &guest.config()));

    assert_eq!(answer["contract"], 1);
    assert_eq!(answer["ok"], true);
    let data = &answer["data"];
    assert_eq!(
        data["generations"],
        json!({"desired": "0123456789ab", "built": "0123456789ab", "booted": "ba9876543210"})
    );
    assert!(
        data["disk"]["bytes"]
            .as_u64()
            .is_some_and(|bytes| bytes > 0)
    );
    assert_eq!(
        data["interfaces"],
        json!([{"name": "enp0s1", "mac": "52:55:55:aa:bb:cc", "ipv4": ["192.0.2.10"]}])
    );
    assert_eq!(data["failed_units"], json!(["limanix-store-guard.service"]));
    assert_eq!(data["owner"], Value::Null);
    assert_eq!(data["problems"].as_array().map(Vec::len), Some(1), "{data}");
    assert_eq!(data["problems"][0]["fact"], "owner");
    assert!(
        data["problems"][0]["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("lmxd is not reachable at ")),
        "{data}"
    );
}

#[test]
fn status_reports_missing_facts_without_failing() {
    let guest = Guest::new();
    let marker = guest
        .root
        .path()
        .join("mnt/limanix/current/flake/runtime.json");
    fs::remove_file(&marker).expect("remove the desired marker");
    fs::create_dir(&marker).expect("a directory is a marker that cannot be read");
    let missing = guest.root.path().join("missing.json");
    let answer = answer(&guest.lmx(&["status", "--json"], &missing));

    let data = &answer["data"];
    assert_eq!(answer["ok"], true);
    assert_eq!(data["generations"]["desired"], Value::Null);
    assert!(
        data["disk"].is_object(),
        "disk does not depend on the configuration"
    );
    assert_eq!(data["interfaces"], Value::Null);
    assert_eq!(data["failed_units"], Value::Null);
    let facts: Vec<&str> = data["problems"]
        .as_array()
        .expect("problems are listed")
        .iter()
        .map(|problem| problem["fact"].as_str().expect("fact name"))
        .collect();
    assert_eq!(
        facts,
        [
            "config",
            "generations",
            "interfaces",
            "failed_units",
            "owner"
        ]
    );
}

#[test]
fn status_text_is_for_people() {
    let guest = Guest::new();
    let output = guest.lmx(&["status"], &guest.config());
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).expect("UTF-8 text");
    assert!(
        text.contains("built 0123456789ab, booted ba9876543210"),
        "{text}"
    );
    assert!(text.contains("Network       enp0s1 192.0.2.10"), "{text}");
    assert!(
        text.contains("Failed units  limanix-store-guard.service"),
        "{text}"
    );
}

#[test]
fn status_names_an_unreadable_disk() {
    let guest = Guest::new();
    fs::remove_dir_all(guest.path("nix/store")).expect("remove the store");
    let answer = answer(&guest.lmx(&["status", "--json"], &guest.config()));
    let problems = answer["data"]["problems"]
        .as_array()
        .expect("problems are listed");
    assert_eq!(answer["data"]["disk"], Value::Null);
    let facts: Vec<&Value> = problems.iter().map(|problem| &problem["fact"]).collect();
    assert_eq!(facts, ["disk", "owner"], "{problems:?}");
}

#[test]
fn owner_operations_without_lmxd_report_an_unavailable_owner() {
    let guest = Guest::new();
    for args in [
        &["store", "reserve", "--json"][..],
        &["apply", "-g", "0123456789ab", "--json"],
        &["apply", "cancel", "-g", "0123456789ab", "--json"],
        &[
            "status",
            "--wait",
            "converged",
            "-g",
            "0123456789ab",
            "--timeout",
            "1s",
            "--json",
        ],
    ] {
        let output = guest.lmx(args, &guest.config());
        assert_eq!(output.status.code(), Some(3), "{args:?}: {output:?}");
        let answer: Value = serde_json::from_slice(&output.stdout).expect("one JSON answer");
        assert_eq!(answer["ok"], false, "{args:?}");
        assert_eq!(answer["error"]["code"], "owner.unavailable", "{args:?}");
    }
}

#[test]
fn version_json_names_the_contract() {
    let guest = Guest::new();
    let answer = answer(&guest.lmx(&["version", "--json"], &guest.config()));
    assert_eq!(
        answer,
        json!({"contract": 1, "ok": true, "data": {"version": env!("CARGO_PKG_VERSION"), "contract": 1}})
    );
}

#[test]
fn unknown_commands_are_usage_errors() {
    let guest = Guest::new();
    let output = guest.lmx(&["frobnicate"], &guest.config());
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: lmx"));
}

#[test]
fn every_way_of_asking_for_help_prints_the_guest_page() {
    let guest = Guest::new();
    for args in [
        &[][..],
        &["help"],
        &["--help"],
        &["-h"],
        &["help", "--help"],
        &["help", "-h"],
    ] {
        let output = guest.lmx(args, &guest.config());
        assert!(output.status.success(), "{args:?}");
        let text = String::from_utf8(output.stdout).expect("UTF-8 text");
        assert!(
            text.starts_with("LimaNix workspace\n\nVM: dev-box (arm64)\nUser: dev\n"),
            "{args:?}: {text}"
        );
        assert!(text.contains("  lmx info "), "{text}");
    }
}

#[test]
fn help_without_metadata_lists_commands_and_fails() {
    let guest = Guest::new();
    let output = guest.lmx(&["help"], &guest.path("missing.json"));
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).expect("UTF-8 text");
    assert!(
        text.contains("Workspace metadata cannot be read: cannot read"),
        "{text}"
    );
    assert!(text.contains("  pbpaste "), "{text}");
}

#[test]
fn help_shows_the_card_of_a_topic_by_name_selector_or_version_line() {
    let guest = Guest::new();
    for topic in ["python", "python-3.12", "lmx:python-3.12"] {
        let output = guest.lmx(&["help", topic], &guest.config());
        assert!(output.status.success(), "{topic}");
        let text = String::from_utf8(output.stdout).expect("UTF-8 text");
        assert!(text.starts_with("  Python 3.12.14\n"), "{topic}: {text}");
        assert!(
            text.contains("  Commands   python, virtualenv, pyright, python-3.12\n"),
            "{text}"
        );
        assert!(
            text.contains("  New venv   python -m venv .venv\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "  Guide      https://limanix.dev/categories/nixos/modules/python/README.html\n"
            ),
            "{text}"
        );
    }
}

#[test]
fn help_for_an_unknown_topic_lists_the_topics_and_fails() {
    let guest = Guest::new();
    for args in [
        &["help", "golang"][..],
        &["--help", "extra"],
        &["-h", "status"],
    ] {
        let output = guest.lmx(args, &guest.config());
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("; topics: python"), "{args:?}: {error}");
    }
}

#[test]
fn help_takes_one_topic() {
    let guest = Guest::new();
    let output = guest.lmx(&["help", "python", "go"], &guest.config());
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn command_help_stays_generated() {
    let guest = Guest::new();
    let output = guest.lmx(&["status", "--help"], &guest.config());
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Usage: lmx status"));
}

#[test]
fn info_shows_the_workspace_and_the_guest() {
    let guest = Guest::new();
    let output = guest.lmx(&["info"], &guest.config());
    let text = String::from_utf8(output.stdout).expect("UTF-8 text");
    assert!(output.status.success(), "{text}");
    assert!(text.starts_with("VM: dev-box (arm64)\n"), "{text}");
    assert!(text.contains("\nKernel        "), "{text}");
    assert!(text.contains("\nDisk          "), "{text}");
    assert!(
        text.contains(
            "\nShared        /home/dev     virtiofs  rw\n              /mnt/limanix  virtiofs  ro\n"
        ),
        "{text}"
    );
    assert!(
        text.ends_with("Failed units  limanix-store-guard.service\n"),
        "{text}"
    );
}

#[test]
fn info_without_metadata_still_shows_the_guest() {
    let guest = Guest::new();
    let output = guest.lmx(&["info"], &guest.path("missing.json"));
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).expect("UTF-8 text");
    assert!(
        text.starts_with("Workspace metadata cannot be read: cannot read"),
        "{text}"
    );
    assert!(text.contains("\nShared        /home/dev "), "{text}");
}

#[test]
fn info_fails_when_a_part_cannot_be_read() {
    let guest = Guest::new();
    fs::remove_file(guest.path("proc/self/mountinfo")).expect("remove the mount table");
    let output = guest.lmx(&["info"], &guest.config());
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).expect("UTF-8 text");
    assert!(
        text.contains("Shared        unavailable: cannot read the mount table"),
        "{text}"
    );
    assert!(
        text.contains("Failed units  limanix-store-guard.service"),
        "{text}"
    );
}

#[test]
fn welcome_summarizes_the_vm() {
    let guest = Guest::new();
    guest.write("proc/uptime", "10920.52 41200.10\n");
    let output = guest.lmx(&["welcome"], &guest.config());
    let text = String::from_utf8(output.stdout).expect("UTF-8 text");
    assert!(output.status.success(), "{text}");
    assert!(!text.contains('\x1b'), "a pipe gets no colors: {text:?}");
    for line in [
        "  ▲ owner    lmxd does not answer; run lmx doctor\n",
        "  ▲ failed   limanix-store-guard.service; run systemctl --failed\n",
        "dev-box  ▲ owner",
        "NixOS 26.05, arm64",
        "  Uptime  3 h\n",
        "  NETWORK\n  192.0.2.10\n  TCP 8080\n",
        "MODULES 0",
        "  SHARED\n  /home/dev     rw\n  /mnt/limanix  ro\n",
        "https://github.com/limanix",
        "https://limanix.dev",
        "nix profile add nixpkgs#ripgrep",
        "nix profile remove ripgrep",
    ] {
        assert!(text.contains(line), "{line}{text}");
    }
    assert!(text.contains("  RAM     7.6 GiB\n"), "{text}");
}

#[test]
fn welcome_without_metadata_still_greets() {
    let guest = Guest::new();
    let output = guest.lmx(&["welcome"], &guest.path("missing.json"));
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("  workspace metadata cannot be read\n")
    );
}

#[test]
fn welcome_fails_without_the_mount_table() {
    let guest = Guest::new();
    fs::remove_file(guest.path("proc/self/mountinfo")).expect("remove the mount table");
    let output = guest.lmx(&["welcome"], &guest.config());
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("  SHARED\n  unavailable; run lmx info\n")
    );
}

#[test]
fn session_passes_one_name_to_the_provider_unchanged() {
    let guest = Guest::new();
    let provider = guest.script("tools/provider", "printf '%s\\n' \"$@\"\nexit 7\n");
    guest.set_session(json!({"command": provider, "providers": []}));
    for name in ["--help", "my project"] {
        let output = guest
            .alias("limanix-session", &[name])
            .output()
            .expect("run limanix-session");
        assert_eq!(output.status.code(), Some(7), "the provider's status");
        assert_eq!(String::from_utf8_lossy(&output.stdout), format!("{name}\n"));
    }
    let output = guest.lmx(&["session", "demo"], &guest.config());
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "demo\n");
}

#[test]
fn session_without_a_provider_suggests_one() {
    let guest = Guest::new();
    for command in [Value::Null, json!("")] {
        guest.set_session(
            json!({"command": command, "providers": [r#"[shell] multiplexer = "tmux""#]}),
        );
        let output = guest
            .alias("limanix-session", &["demo"])
            .output()
            .expect("run limanix-session");
        assert_eq!(output.status.code(), Some(127), "{command}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "No session provider is configured in this VM.\n\
             Choose a session provider in limanix.toml: [shell] multiplexer = \"tmux\"\n\
             Apply the configuration with limanix update --config <file> before reconnecting.\n"
        );
    }
}

#[test]
fn session_reports_a_provider_that_cannot_start() {
    let guest = Guest::new();
    guest.set_session(json!({"command": guest.path("missing/provider"), "providers": []}));
    let output = guest
        .alias("limanix-session", &["demo"])
        .output()
        .expect("run limanix-session");
    assert_eq!(output.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("lmx: cannot run "));

    let output = guest
        .alias("limanix-session", &["demo"])
        .env("LMX_CONFIG", guest.path("missing.json"))
        .output()
        .expect("run limanix-session");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("lmx: cannot read "));
}

#[test]
fn session_names_are_one_nonempty_argument() {
    let guest = Guest::new();
    for args in [&[][..], &[""], &["a", "b"]] {
        let output = guest
            .alias("limanix-session", args)
            .output()
            .expect("run limanix-session");
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "Usage: limanix-session NAME (one nonempty session name)\n"
        );
    }
}

#[test]
fn clipboard_aliases_take_no_arguments() {
    let guest = Guest::new();
    for (name, usage) in [
        ("pbcopy", "Usage: pbcopy < FILE\n"),
        ("pbpaste", "Usage: pbpaste\n"),
    ] {
        let output = guest
            .alias(name, &["extra"])
            .output()
            .expect("run the alias");
        assert_eq!(output.status.code(), Some(2), "{name}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), usage);
    }
}

#[test]
fn pbcopy_writes_the_clipboard_to_the_terminal() {
    let guest = Guest::new();
    guest.write("tty", "");
    let output = run_with_input(
        guest
            .alias("pbcopy", &[])
            .env("LMX_TTY_OUT", guest.path("tty")),
        b"hello\n",
    );
    assert!(output.status.success());
    assert_eq!(
        fs::read(guest.path("tty")).expect("read the terminal"),
        b"\x1b]52;c;aGVsbG8K\x07"
    );
}

#[test]
fn pbcopy_needs_a_terminal() {
    let guest = Guest::new();
    let output = run_with_input(
        guest
            .alias("pbcopy", &[])
            .env("LMX_TTY_OUT", guest.path("missing/tty")),
        b"hello",
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "pbcopy needs the terminal of a limanix shell session.\n"
    );
}

#[test]
fn pbpaste_prints_the_terminal_reply() {
    let guest = Guest::new();
    guest.write("reply", "\x1b]52;c;aGVsbG8gd29ybGQ=\x07");
    guest.write("request", "");
    let output = guest
        .alias("pbpaste", &[])
        .env("LMX_TTY_IN", guest.path("reply"))
        .env("LMX_TTY_OUT", guest.path("request"))
        .output()
        .expect("run pbpaste");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"hello world");
    assert_eq!(
        fs::read(guest.path("request")).expect("read the request"),
        b"\x1b]52;c;?\x07"
    );
}

#[test]
fn pbpaste_explains_an_unanswered_request() {
    let guest = Guest::new();
    guest.write("reply", "");
    guest.write("request", "");
    let output = guest
        .alias("pbpaste", &[])
        .env("LMX_TTY_IN", guest.path("reply"))
        .env("LMX_TTY_OUT", guest.path("request"))
        .output()
        .expect("run pbpaste");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("or paste with Cmd+V."));
}

#[test]
fn pbpaste_needs_a_terminal() {
    let guest = Guest::new();
    let output = guest
        .alias("pbpaste", &[])
        .env("LMX_TTY_IN", guest.path("missing/tty"))
        .output()
        .expect("run pbpaste");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "pbpaste needs the terminal of a limanix shell session.\n"
    );
}

#[test]
fn clipboard_subcommands_copy_and_paste() {
    let guest = Guest::new();
    guest.write("tty", "");
    let output = run_with_input(
        guest
            .command(&["clipboard", "copy"], &guest.config())
            .env("LMX_TTY_OUT", guest.path("tty")),
        b"hello\n",
    );
    assert!(output.status.success());
    assert_eq!(
        fs::read(guest.path("tty")).expect("read the terminal"),
        b"\x1b]52;c;aGVsbG8K\x07"
    );

    guest.write("reply", "\x1b]52;c;aGVsbG8gd29ybGQ=\x07");
    guest.write("request", "");
    let output = guest
        .command(&["clipboard", "paste"], &guest.config())
        .env("LMX_TTY_IN", guest.path("reply"))
        .env("LMX_TTY_OUT", guest.path("request"))
        .output()
        .expect("run lmx clipboard paste");
    assert!(output.status.success());
    assert_eq!(output.stdout, b"hello world");
}

#[test]
fn clipboard_goes_through_tmux() {
    let guest = Guest::new();
    let bin = fake_tmux(&guest, true);
    let output = run_with_input(in_tmux(&mut guest.alias("pbcopy", &[]), &bin), b"copied");
    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(guest.path("tmux/buffer")).expect("read the buffer"),
        "copied"
    );

    let output = in_tmux(&mut guest.alias("pbpaste", &[]), &bin)
        .output()
        .expect("run pbpaste");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "pasted");
    let calls = fs::read_to_string(guest.path("tmux/calls")).expect("read the calls");
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        [
            "load-buffer -w -",
            "list-buffers -F #{buffer_created} #{buffer_name}",
            "refresh-client -l",
            "list-buffers -F #{buffer_created} #{buffer_name}",
            "save-buffer -b buffer1 -",
        ]
    );
}

#[test]
fn pbpaste_through_tmux_gives_up_after_the_timeout() {
    let guest = Guest::new();
    let bin = fake_tmux(&guest, false);
    let output = in_tmux(&mut guest.alias("pbpaste", &[]), &bin)
        .env("LMX_PASTE_TIMEOUT", "1")
        .output()
        .expect("run pbpaste");
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("or paste with Cmd+V."));
}

#[test]
fn a_closed_standard_output_ends_quietly() {
    let guest = Guest::new();
    for args in [
        &["status"][..],
        &["status", "--json"],
        &["version"],
        &["info"],
        &["welcome"],
        &["dotfiles"],
        &[],
    ] {
        let (reader, writer) = io::pipe().expect("pipe");
        drop(reader);
        let output = guest
            .command(args, &guest.config())
            .stdout(writer)
            .output()
            .expect("run lmx");
        assert_eq!(output.status.code(), Some(0), "{args:?}");
        assert!(
            output.stderr.is_empty(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn doctor_without_lmxd_reports_the_owner_and_reads_the_markers() {
    let guest = Guest::new();
    let output = guest.lmx(&["doctor", "--json"], &guest.config());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let answer: Value = serde_json::from_slice(&output.stdout).expect("one JSON answer");
    let checks: Vec<(&str, &str)> = answer["data"]["checks"]
        .as_array()
        .expect("checks")
        .iter()
        .map(|check| {
            (
                check["check"].as_str().unwrap_or_default(),
                check["status"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        checks,
        [
            ("config", "ok"),
            ("owner", "failed"),
            ("generations", "warning")
        ]
    );

    let short = guest.lmx(&["status", "--short"], &guest.config());
    assert!(short.status.success(), "{short:?}");
    assert_eq!(String::from_utf8_lossy(&short.stdout), "lmxd?\n");
}

fn listening_guest() -> Guest {
    let guest = Guest::new();
    guest.write("proc/net/tcp", TCP);
    guest.write("proc/net/udp", EMPTY_UDP);
    guest.write("proc/4242/comm", "python3\n");
    fs::create_dir_all(guest.path("proc/4242/fd")).expect("create fd");
    symlink("socket:[4242]", guest.path("proc/4242/fd/3")).expect("link the socket");
    guest.write(
        "etc/passwd",
        "root:x:0:0::/root:/bin/sh\ndev:x:1000:100::/home/dev:/bin/sh\n",
    );
    guest
}

#[test]
fn net_check_finds_a_listener_that_only_the_guest_reaches() {
    let guest = listening_guest();
    let output = guest.lmx(&["net", "check", "8080", "--json"], &guest.config());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let answer: Value = serde_json::from_slice(&output.stdout).expect("one JSON answer");
    assert_eq!(
        answer["data"],
        json!({
            "port": 8080,
            "protocol": "tcp",
            "checks": [
                {
                    "check": "firewall",
                    "status": "ok",
                    "message": "TCP 8080 is open in the guest firewall."
                },
                {
                    "check": "listener",
                    "status": "failed",
                    "message": "TCP 8080 listens on 127.0.0.1 only and is reachable only inside the guest.",
                    "hint": "Make the application listen on 0.0.0.0 or the guest address."
                },
                {
                    "check": "process",
                    "status": "ok",
                    "message": "python3 (pid 4242) holds the socket of user dev."
                }
            ]
        })
    );
}

#[test]
fn net_listeners_reports_each_socket_with_its_visible_processes() {
    let guest = listening_guest();
    guest.write(
        "proc/net/udp6",
        "sl local_address remote_address st tx_queue rx_queue tr tm->when retrnsmt uid timeout inode ref pointer drops\n\
         0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000 999 0 7654 2 0 0\n",
    );
    let output = guest.lmx(&["net", "listeners", "--json"], &guest.config());
    assert_eq!(
        answer(&output),
        json!({"contract": 1, "ok": true, "data": {"listeners": [
            {"protocol":"tcp", "address":"127.0.0.1", "port":8080, "inode":4242, "uid":1000,
             "user":"dev", "processes":[{"pid":4242, "command":"python3"}], "processes_complete":true},
            {"protocol":"udp", "address":"::1", "port":8080, "inode":7654, "uid":999,
             "user":null, "processes":[], "processes_complete":true}
        ]}})
    );

    let output = guest.lmx(&["net", "listeners"], &guest.config());
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    let mut rows = text.lines();
    assert_eq!(
        rows.next()
            .expect("header")
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["PROTO", "ADDRESS", "PORT", "PROCESS", "USER"]
    );
    let tcp = rows.next().expect("TCP row");
    for item in ["tcp", "127.0.0.1", "8080", "python3", "4242", "dev"] {
        assert!(tcp.contains(item), "{tcp}");
    }
    assert!(rows.next().expect("UDP row").contains("::1"), "{text}");
}

#[test]
fn net_listeners_distinguishes_empty_tables_from_a_failed_read() {
    let guest = Guest::new();
    guest.write("proc/net/udp", EMPTY_UDP);
    let output = guest.lmx(&["net", "listeners", "--json"], &guest.config());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error: Value = serde_json::from_slice(&output.stdout).expect("error answer");
    assert_eq!(error["ok"], false);
    assert_eq!(error["error"]["code"], "listeners.unavailable");

    guest.write("proc/net/tcp", TCP.lines().next().expect("TCP header"));
    let output = guest.lmx(&["net", "listeners", "--json"], &guest.config());
    assert_eq!(answer(&output)["data"]["listeners"], json!([]));
    let output = guest.lmx(&["net", "listeners"], &guest.config());
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"No listening sockets.\n");
}

#[test]
fn net_listeners_watch_streams_changes_and_stops_on_a_table_error() {
    let guest = Guest::new();
    guest.write("proc/net/tcp", TCP.lines().next().expect("TCP header"));
    guest.write("proc/net/udp", EMPTY_UDP);
    guest.write("proc/net/new", TCP);
    let mut child = guest
        .command(&["net", "listeners", "--watch", "--json"], &guest.config())
        .stdout(Stdio::piped())
        .spawn()
        .expect("watch listeners");
    let mut lines = BufReader::new(child.stdout.take().expect("watch stdout")).lines();
    let mut next = || -> Value {
        let line = lines.next().expect("another event").expect("watch line");
        serde_json::from_str(&line).expect("one JSON event")
    };
    thread::scope(|scope| {
        // Bound even a read blocked waiting for a missing event and reap the watcher.
        let waiter = scope.spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while child.try_wait().expect("watch status").is_none() {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            child.wait().expect("reap watch")
        });
        assert_eq!(
            next(),
            json!({"event":"snapshot","contract":1,"listeners":[]})
        );
        fs::rename(guest.path("proc/net/new"), guest.path("proc/net/tcp")).expect("publish TCP");
        assert_eq!(
            next(),
            json!({"event":"listening", "protocol":"tcp", "address":"127.0.0.1", "port":8080,
                   "inode":4242, "uid":1000, "user":null, "processes":[], "processes_complete":true})
        );
        fs::remove_file(guest.path("proc/net/tcp")).expect("lose the TCP table");
        let failure = next();
        assert_eq!(failure["ok"], false);
        assert_eq!(failure["error"]["code"], "listeners.unavailable");
        assert_eq!(waiter.join().expect("watch finished").code(), Some(1));
    });
    assert!(lines.next().is_none(), "no spurious close on a failed read");
}

#[test]
fn logs_show_the_latest_run_of_a_kind() {
    let guest = Guest::new();
    let output = guest.lmx(&["logs", "apply"], &guest.config());
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "system-apply-2, generation 0123456789ab, 2026-10-07 09:12:03 UTC\n\
         applying generation 0123456789ab\n\
         building the system configuration...\n"
    );

    let output = guest.lmx(&["logs", "health"], &guest.config());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("run sudo lmx logs health"),
        "{output:?}"
    );
}

#[test]
fn history_reads_only_summaries_and_logs_select_the_same_run_across_boots() {
    let guest = Guest::new();
    let id = "0123456789abcdef00000001";
    let failed = json!({
        "run_id": id, "kind": "SystemApply", "task": "system-apply-1",
        "state": "failed", "generation": "g2", "step": "build", "started_at": 1791364323000u64,
        "duration_ms": 8530, "error_code": "apply.build_failed", "exit_code": 1
    });
    let collected = json!({
        "run_id": "0123456789abcdef00000002", "kind": "StoreCollect", "task": "store-collect-1",
        "state": "success", "started_at": 1791364300000u64, "duration_ms": 5
    });
    let entry = |run: &Value| {
        json!({
            "LMX_KIND": run["kind"], "LMX_RUN_ID": run["run_id"], "LMX_SUMMARY": run.to_string()
        })
    };
    let apply = entry(&failed);
    let collect = entry(&collected);
    let begin = json!({"LMX_TASK":"system-apply-1","LMX_GENERATION":"g2","MESSAGE":"applying generation g2","_PID":"812"});
    let end = json!({"LMX_TASK":"system-apply-1","MESSAGE":"failed to build g2","_PID":"812"});
    let journal = guest.script(
        "bin/journalctl",
        &format!(
            r#"case "$*" in
  *'-b0'*|*'-b-1'*) exit 1 ;;
  *'--output-fields=LMX_RUN_ID,LMX_KIND,LMX_SUMMARY --reverse --lines=20 _UID=0 LMX_EVENT=finished')
    printf '%s\n' '{apply}' '{collect}' ;;
  *'--reverse --lines=1 _UID=0 LMX_EVENT=finished LMX_KIND=SystemApply')
    printf '%s\n' '{apply}' ;;
  *'--reverse --lines=20 _UID=0 LMX_EVENT=finished LMX_KIND=SystemHealth') ;;
  *'_UID=0 LMX_KIND=SystemApply LMX_RUN_ID={id}') printf '%s\n' '{begin}' '{end}' ;;
  *'_UID=0 LMX_KIND=SystemHealth LMX_RUN_ID={id}') ;;
  *) echo 'unexpected query' >&2; exit 1 ;;
esac
"#
        ),
    );
    guest.configure(|cfg| cfg["tools"]["journalctl"] = json!(journal));
    let output = guest.lmx(&["history", "--json"], &guest.config());
    assert_eq!(
        answer(&output),
        json!({"contract": 1, "ok": true, "data": {"operations": [failed, collected]}})
    );
    let output = guest.lmx(&["history", "apply", "--limit", "1"], &guest.config());
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    for item in ["2026-10-07 09:12:03 UTC", "SystemApply", "failed", "8s", id] {
        assert!(text.contains(item), "{text}");
    }
    let output = guest.lmx(&["history", "health", "--json"], &guest.config());
    assert_eq!(answer(&output)["data"]["operations"], json!([]));

    let output = guest.lmx(&["logs", "apply", "--run", id], &guest.config());
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("applying generation g2\nfailed to build g2"),
        "{text}"
    );
    let output = guest.lmx(&["logs", "health", "--run", id], &guest.config());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains(id));
    for args in [
        &["history", "--limit", "0"][..],
        &["logs", "apply", "--run", "bad-id"],
        &["logs", "apply", "--run", id, "--previous"],
    ] {
        let output = guest.lmx(args, &guest.config());
        assert_eq!(output.status.code(), Some(2), "{output:?}");
    }
}

#[test]
fn history_reports_an_unreadable_or_unavailable_journal() {
    let guest = Guest::new();
    for (path, code) in [
        (tools().journalctl.clone(), "permission.denied"),
        (guest.path("missing"), "journal.unavailable"),
    ] {
        guest.configure(|cfg| cfg["tools"]["journalctl"] = json!(path));
        let output = guest.lmx(&["history", "--json"], &guest.config());
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let envelope: Value = serde_json::from_slice(&output.stdout).expect("error answer");
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["error"]["code"], code);
    }
}

#[test]
fn dotfiles_link_links_the_entries_into_the_home() {
    let (guest, _) = dotfiles_guest();
    let output = guest.lmx(&["dotfiles", "link"], &guest.config());
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "linked    ~/.tmux.conf\n\
         linked    ~/.zshrc\n\
         linked    ~/.config/nvim\n\
         linked    ~/.config/starship.toml\n\
         removed   ~/.vimrc\n\
         conflict  ~/.gitconfig is a file\n"
    );
    assert!(output.stderr.is_empty(), "{output:?}");

    let home = guest.path("home/dev");
    for name in [
        ".tmux.conf",
        ".zshrc",
        ".config/nvim",
        ".config/starship.toml",
    ] {
        assert_eq!(
            fs::read_link(home.join(name)).expect("a link"),
            guest.path("mnt/dotfiles").join(name),
            "{name}"
        );
    }
    assert_eq!(
        fs::read_to_string(home.join(".config/nvim/init.lua")).expect("read through the link"),
        "-- nvim"
    );
    assert!(
        fs::symlink_metadata(home.join(".config"))
            .expect("~/.config")
            .is_dir()
    );
    assert_eq!(
        fs::read_to_string(home.join(".gitconfig")).expect("the guest's own file"),
        "guest"
    );
    for name in [".vimrc", ".git", ".DS_Store", "README.md"] {
        assert!(fs::symlink_metadata(home.join(name)).is_err(), "{name}");
    }

    let output = guest.lmx(&["dotfiles", "link", "--quiet"], &guest.config());
    assert!(output.status.success(), "{output:?}");
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "{output:?}"
    );
}

#[test]
fn dotfiles_show_the_links_without_changing_them() {
    let (guest, _) = dotfiles_guest();
    let home = guest.path("home/dev");
    fs::create_dir_all(home.join(".config")).expect("create ~/.config");
    symlink(
        guest.path("mnt/dotfiles/.config/nvim"),
        home.join(".config/nvim"),
    )
    .expect("link nvim");
    let dotfiles = guest.path("mnt/dotfiles");
    for args in [&["dotfiles"][..], &["dotfiles", "status"]] {
        let output = guest.lmx(args, &guest.config());
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!(
                "Dotfiles  {}\n\
                 Home      {}\n\
                 \n\
                 linked    ~/.config/nvim\n\
                 missing   ~/.tmux.conf\n\
                 missing   ~/.zshrc\n\
                 missing   ~/.config/starship.toml\n\
                 stale     ~/.vimrc links to {}\n\
                 conflict  ~/.gitconfig is a file\n\
                 \n\
                 Open a new shell, or run lmx dotfiles link, to update the links.\n\
                 Move the conflicting paths aside, then open a new shell.\n",
                dotfiles.display(),
                home.display(),
                dotfiles.join(".vimrc").display()
            )
        );
    }
    assert!(fs::symlink_metadata(home.join(".zshrc")).is_err());
    assert!(fs::symlink_metadata(home.join(".vimrc")).is_ok());
}

#[test]
fn dotfiles_link_runs_only_as_the_development_account() {
    let (guest, uid) = dotfiles_guest();
    guest.configure(|config| config["user"]["uid"] = json!(uid + 1));
    let output = guest.lmx(&["dotfiles", "link", "--quiet"], &guest.config());
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "lmx: lmx dotfiles link runs only as dev (uid {}), not as uid {uid}: the links in {} \
             belong to dev\n",
            uid + 1,
            guest.path("home/dev").display()
        )
    );
    assert!(fs::symlink_metadata(guest.path("home/dev/.zshrc")).is_err());
}

#[test]
fn dotfiles_without_a_directory_do_nothing() {
    let guest = Guest::new();
    let output = guest.lmx(&["dotfiles", "link", "--quiet"], &guest.config());
    assert!(output.status.success(), "{output:?}");
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "{output:?}"
    );
    for args in [&["dotfiles"][..], &["dotfiles", "link"]] {
        let output = guest.lmx(args, &guest.config());
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "No dotfiles are configured in this VM.\n\
             Set [shell] dotfiles in limanix.toml, then run limanix update on the Mac.\n"
        );
    }
}

#[test]
fn dotfiles_fail_without_the_mounted_directory() {
    let (guest, _) = dotfiles_guest();
    let dotfiles = guest.path("mnt/dotfiles");
    fs::rename(&dotfiles, guest.path("mnt/elsewhere")).expect("move the dotfiles away");
    for args in [&["dotfiles", "link", "--quiet"][..], &["dotfiles"]] {
        let output = guest.lmx(args, &guest.config());
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).starts_with(&format!(
                "lmx: cannot read the dotfiles at {}: ",
                dotfiles.display()
            )),
            "{args:?}: {output:?}"
        );
    }
    assert!(
        fs::symlink_metadata(guest.path("home/dev/.vimrc")).is_ok(),
        "no link is removed while the dotfiles cannot be read"
    );

    let output = guest.lmx(&["dotfiles", "link"], &guest.path("missing.json"));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("lmx: cannot read "));
}

#[test]
fn dotfiles_change_nothing_while_they_are_not_mounted() {
    let (guest, _) = dotfiles_guest();
    let dotfiles = guest.path("mnt/dotfiles");
    let output = guest.lmx(&["dotfiles", "link", "--quiet"], &guest.config());
    assert!(output.status.success(), "{output:?}");

    fs::remove_dir_all(&dotfiles).expect("remove the dotfiles");
    fs::create_dir(&dotfiles).expect("leave the empty mount point");
    guest.write("proc/self/mountinfo", MOUNTINFO);
    for args in [&["dotfiles", "link", "--quiet"][..], &["dotfiles"]] {
        let output = guest.lmx(args, &guest.config());
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!(
                "lmx: the dotfiles at {} are not mounted\n",
                dotfiles.display()
            ),
            "{args:?}"
        );
    }
    for name in [".zshrc", ".tmux.conf", ".config/nvim"] {
        assert!(
            fs::symlink_metadata(guest.path(&format!("home/dev/{name}"))).is_ok(),
            "{name} was removed while the dotfiles were not mounted"
        );
    }

    let output = guest.lmx(&["doctor", "--json"], &guest.config());
    let answer: Value = serde_json::from_slice(&output.stdout).expect("one JSON answer");
    let checks = answer["data"]["checks"].as_array().expect("checks");
    assert_eq!(
        checks.last(),
        Some(&json!({
            "check": "dotfiles",
            "status": "failed",
            "message": format!("the dotfiles at {} are not mounted", dotfiles.display()),
            "hint": "The host mounts the directory; limanix update on the Mac mounts it again."
        }))
    );
}

#[test]
fn doctor_checks_the_dotfiles_when_there_are_some() {
    let (guest, _) = dotfiles_guest();
    let dotfiles = guest.path("mnt/dotfiles");
    let check = |guest: &Guest| {
        let output = guest.lmx(&["doctor", "--json"], &guest.config());
        let answer: Value = serde_json::from_slice(&output.stdout).expect("one JSON answer");
        let checks = answer["data"]["checks"].as_array().expect("checks").clone();
        assert_eq!(
            checks
                .iter()
                .filter(|check| check["check"] == "dotfiles")
                .count(),
            1,
            "{checks:?}"
        );
        checks.last().expect("a last check").clone()
    };

    assert_eq!(
        check(&guest),
        json!({
            "check": "dotfiles",
            "status": "warning",
            "message": format!(
                "~/.gitconfig is in the way of the dotfiles from {}.",
                dotfiles.display()
            ),
            "hint": "Move it aside, then open a new shell."
        })
    );

    fs::remove_file(guest.path("home/dev/.gitconfig")).expect("move the file aside");
    let output = guest.lmx(&["dotfiles", "link", "--quiet"], &guest.config());
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        check(&guest),
        json!({
            "check": "dotfiles",
            "status": "ok",
            "message": format!("5 dotfiles from {} are linked.", dotfiles.display())
        })
    );

    fs::rename(&dotfiles, guest.path("mnt/elsewhere")).expect("move the dotfiles away");
    let failed = check(&guest);
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(
        failed["hint"],
        "The host mounts the directory; limanix update on the Mac mounts it again."
    );
}
