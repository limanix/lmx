//! Command-line interface of `lmx`.
//!
//! The other names of the binary keep the syntax of the commands they replaced and are parsed in
//! `main`; `lmx`, `lmx --help` and `lmx -h` print the guest help page instead of the generated one.

use std::{ffi::OsString, time::Duration};

use clap::{Arg, ArgAction, Args, Parser, Subcommand, ValueEnum};

/// Guest owner command of a LimaNix VM.
#[derive(Debug, Parser)]
#[command(
    name = "lmx",
    version,
    override_usage = "lmx [COMMAND]",
    disable_help_subcommand = true,
    disable_help_flag = true,
    disable_version_flag = true,
    arg = Arg::new("help")
        .short('h')
        .long("help")
        .action(ArgAction::Help)
        .global(true)
        .help("Print the guest help page, or the help of the command it follows."),
    arg = Arg::new("version")
        .short('V')
        .long("version")
        .action(ArgAction::Version)
        .help("Print the version of lmx.")
)]
pub(crate) struct Cli {
    /// Command to run; without one, `lmx` prints the guest help page.
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

/// Commands of `lmx`.
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Show the workspace and its commands, or what a module gives you.
    // `lmx help --help` and `lmx help -h` print the page too, as the platform's shell `lmx` did.
    #[command(
        override_usage = "lmx help [TOPIC]",
        disable_help_flag = true,
        arg = Arg::new("help").short('h').long("help").action(ArgAction::SetTrue).hide(true)
    )]
    Help(HelpArgs),
    /// Show the kernel, guest disk, shared folders and failed units.
    Info,
    /// Show the workspace welcome again.
    Welcome,
    /// Show generations, disk usage, network interfaces and failed units.
    #[command(override_usage = "lmx status [--json]
       lmx status --short
       lmx status --wait converged --generation GENERATION [--timeout DURATION] [--json]")]
    Status(StatusArgs),
    /// List active lmxd operations or inspect a run by ID.
    #[command(override_usage = "lmx op [--json]
       lmx op show ID [--json]
       lmx op watch ID [--output] [--json]")]
    Op(OperationsArgs),
    /// Diagnose the configuration, lmxd and the generations, with what to do next.
    #[command(override_usage = "lmx doctor [--json]")]
    Doctor(OutputArgs),
    /// Check the network inside this VM.
    #[command(subcommand)]
    Net(NetCommand),
    /// Show completed operations from the journal, newest first.
    #[command(override_usage = "sudo lmx history [KIND] [--limit N] [--json]")]
    History(HistoryArgs),
    /// Show journal output for a specific run or the latest run of a kind.
    #[command(override_usage = "sudo lmx logs KIND [--previous | --run ID]")]
    Logs(LogsArgs),
    /// Show the lmx version and the host contract it speaks.
    #[command(override_usage = "lmx version [--json]")]
    Version(OutputArgs),
    /// Keep room in the Nix store; the work runs in lmxd.
    #[command(subcommand)]
    Store(StoreCommand),
    /// Build a requested generation for the next boot; the work runs in lmxd.
    #[command(override_usage = "sudo lmx apply --generation GENERATION [--follow] [--json]")]
    Apply(ApplyArgs),
    /// Use the Mac clipboard through the terminal; also installed as pbcopy and pbpaste.
    #[command(subcommand)]
    Clipboard(ClipboardCommand),
    /// Open a named session with the selected provider; also installed as limanix-session.
    #[command(override_usage = "lmx session NAME")]
    Session(SessionArgs),
    /// Show which of your dotfiles from the Mac are linked into your home, or link them.
    #[command(override_usage = "lmx dotfiles [status]")]
    Dotfiles(DotfilesArgs),
}

/// Arguments of `lmx help`.
#[derive(Debug, Args)]
pub(crate) struct HelpArgs {
    /// Module to explain, such as `python`, `python-3.12` or `lmx:python-3.12`.
    pub(crate) topic: Option<String>,
}

/// Arguments of `lmx status`.
#[derive(Debug, Args)]
pub(crate) struct StatusArgs {
    /// Print only what needs attention, such as `restart`, for tmux and the prompt.
    #[arg(long, conflicts_with_all = ["wait", "json"])]
    pub(crate) short: bool,
    /// Wait until the guest reaches this state, then answer; the host waits so after a restart. A
    /// failed finalize of the generation answers at once.
    #[arg(long, value_enum, requires = "generation")]
    pub(crate) wait: Option<Goal>,
    /// Generation the wait is for.
    #[arg(short, long, requires = "wait")]
    pub(crate) generation: Option<String>,
    /// Longest wait, such as 90s, 10m or 1h [default: 10m].
    #[arg(long, value_parser = duration, requires = "wait")]
    pub(crate) timeout: Option<Duration>,
    /// Output selection.
    #[command(flatten)]
    pub(crate) output: OutputArgs,
}

/// A state `lmx status --wait` waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Goal {
    /// The generation is booted, healthy and finalized.
    Converged,
}

/// Arguments of `lmx op`. Without a subcommand it lists active runs.
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(crate) struct OperationsArgs {
    /// Inspect one run instead of listing active runs.
    #[command(subcommand)]
    pub(crate) command: Option<OperationsCommand>,
    /// Output selection for the list.
    #[command(flatten)]
    pub(crate) output: OutputArgs,
}

/// Read-only queries for a single run.
#[derive(Debug, Subcommand)]
pub(crate) enum OperationsCommand {
    /// Show one active or recently completed operation by run ID.
    #[command(override_usage = "lmx op show ID [--json]")]
    Show(RunArgs),
    /// Follow an existing operation until it ends. Disconnecting leaves it running.
    #[command(override_usage = "lmx op watch ID [--output] [--json]")]
    Watch {
        /// The run to follow and how to display it.
        #[command(flatten)]
        run: RunArgs,
        /// Include live process output. Requires root.
        #[arg(long)]
        output: bool,
    },
}

/// Selection shared by `op show` and `op watch`.
#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// Run ID from lmx op.
    #[arg(value_parser = clap::builder::NonEmptyStringValueParser::new())]
    pub(crate) id: String,
    /// Output selection.
    #[command(flatten)]
    pub(crate) output: OutputArgs,
}

/// Arguments of `lmx apply`.
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub(crate) struct ApplyArgs {
    /// Another apply operation.
    #[command(subcommand)]
    pub(crate) command: Option<ApplyCommand>,
    /// Generation to apply from its directory under the host's mounted generations.
    #[arg(short, long, required = true)]
    pub(crate) generation: Option<String>,
    /// Follow the apply until it ends, with the build's output.
    #[arg(long)]
    pub(crate) follow: bool,
    /// Output selection.
    #[command(flatten)]
    pub(crate) output: OutputArgs,
}

/// Apply operations besides starting one.
#[derive(Debug, Subcommand)]
pub(crate) enum ApplyCommand {
    /// Cancel the apply of a generation and wait until it stops.
    #[command(override_usage = "sudo lmx apply cancel --generation GENERATION [--json]")]
    Cancel(CancelArgs),
}

/// Arguments of `lmx apply cancel`.
#[derive(Debug, Args)]
pub(crate) struct CancelArgs {
    /// Generation whose apply to cancel.
    #[arg(short, long)]
    pub(crate) generation: String,
    /// Output selection.
    #[command(flatten)]
    pub(crate) output: OutputArgs,
}

/// Network discovery and diagnostics.
#[derive(Debug, Subcommand)]
pub(crate) enum NetCommand {
    /// Check why a port of this VM may be unreachable from the Mac: firewall, listener and process.
    #[command(override_usage = "lmx net check PORT [--udp] [--json]")]
    Check(NetCheckArgs),
    /// List TCP and UDP listeners and their visible processes.
    #[command(override_usage = "lmx net listeners [--watch] [--json]")]
    Listeners(NetListenersArgs),
}

/// Arguments of `lmx net listeners`.
#[derive(Debug, Args)]
pub(crate) struct NetListenersArgs {
    /// Show the initial snapshot, then check for changes every second. With --json, emit JSON Lines.
    #[arg(long)]
    pub(crate) watch: bool,
    /// Output selection.
    #[command(flatten)]
    pub(crate) output: OutputArgs,
}

/// Arguments of `lmx net check`.
#[derive(Debug, Args)]
pub(crate) struct NetCheckArgs {
    /// Port to check.
    #[arg(value_parser = clap::value_parser!(u16).range(1..))]
    pub(crate) port: u16,
    /// Check a UDP port instead of a TCP one.
    #[arg(long)]
    pub(crate) udp: bool,
    /// Output selection.
    #[command(flatten)]
    pub(crate) output: OutputArgs,
}

/// Arguments of `lmx history`.
#[derive(Debug, Args)]
pub(crate) struct HistoryArgs {
    /// Restrict results to one kind of operation.
    #[arg(value_enum)]
    pub(crate) kind: Option<LogKind>,
    /// Maximum number of completed operations.
    #[arg(long, default_value_t = 20, value_name = "N", value_parser = positive_limit)]
    pub(crate) limit: usize,
    /// Output selection.
    #[command(flatten)]
    pub(crate) output: OutputArgs,
}

/// A positive journal record count.
fn positive_limit(value: &str) -> Result<usize, &'static str> {
    value
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or("expected a positive integer")
}

/// Accept only IDs produced by the daemon as journal selectors.
fn run_id(value: &str) -> Result<String, &'static str> {
    lmx_model::valid_run_id(value)
        .then(|| value.to_owned())
        .ok_or("expected a run ID from lmx op or lmx history")
}

/// Arguments of `lmx logs`.
#[derive(Debug, Args)]
pub(crate) struct LogsArgs {
    /// Kind of lmxd task.
    #[arg(value_enum)]
    pub(crate) kind: LogKind,
    /// Read the boot before the running one, such as the one that built the running generation.
    #[arg(long)]
    pub(crate) previous: bool,
    /// Find one run by ID across boots.
    #[arg(long, value_name = "ID", conflicts_with = "previous", value_parser = run_id)]
    pub(crate) run: Option<String>,
}

/// Kinds of `lmxd` tasks whose output `lmx logs` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum LogKind {
    /// Builds of a mounted generation.
    Apply,
    /// Health checks of the booted generation.
    Health,
    /// Removals of older generations after a healthy boot.
    Finalize,
    /// Collections of unreferenced store paths.
    Collect,
    /// Reports of the garbage-collector roots.
    Roots,
}

impl LogKind {
    /// Name on the command line, such as `apply`.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Health => "health",
            Self::Finalize => "finalize",
            Self::Collect => "collect",
            Self::Roots => "roots",
        }
    }

    /// Task kind of `lmxd`, as its journal field `LMX_KIND` names it.
    pub(crate) const fn task_kind(self) -> &'static str {
        match self {
            Self::Apply => "SystemApply",
            Self::Health => "SystemHealth",
            Self::Finalize => "SystemFinalize",
            Self::Collect => "StoreCollect",
            Self::Roots => "StoreRoots",
        }
    }
}

/// Store operations.
#[derive(Debug, Subcommand)]
pub(crate) enum StoreCommand {
    /// Collect unreferenced store paths when free space is low;
    /// the host runs it before it stops the VM.
    #[command(override_usage = "sudo lmx store reserve [--json]")]
    Reserve(OutputArgs),
}

/// Clipboard operations.
#[derive(Debug, Subcommand)]
pub(crate) enum ClipboardCommand {
    /// Copy standard input to the Mac clipboard.
    #[command(override_usage = "lmx clipboard copy < FILE")]
    Copy,
    /// Print the Mac clipboard, if the terminal allows reads.
    Paste,
}

/// Arguments of `lmx session`.
#[derive(Debug, Args)]
pub(crate) struct SessionArgs {
    /// Session name, passed to the provider unchanged; put -- before a name that starts with -.
    pub(crate) name: OsString,
}

/// Arguments of `lmx dotfiles`.
#[derive(Debug, Args)]
pub(crate) struct DotfilesArgs {
    /// Dotfiles operation; without one, `lmx dotfiles` shows the links.
    #[command(subcommand)]
    pub(crate) command: Option<DotfilesCommand>,
}

/// Dotfiles operations.
#[derive(Debug, Subcommand)]
pub(crate) enum DotfilesCommand {
    /// Show the linked entries, the conflicts and the missing links without changing anything.
    Status,
    /// Link the dotfiles into your home; every shell of yours does it as it starts.
    #[command(override_usage = "lmx dotfiles link [--quiet]")]
    Link(LinkArgs),
}

/// Arguments of `lmx dotfiles link`.
#[derive(Debug, Args)]
pub(crate) struct LinkArgs {
    /// Print nothing but errors, as a starting shell runs it.
    #[arg(long)]
    pub(crate) quiet: bool,
}

/// Output selection shared by commands that answer the host.
#[derive(Debug, Args)]
pub(crate) struct OutputArgs {
    /// Answer with the JSON host contract instead of text.
    #[arg(long)]
    pub(crate) json: bool,
}

/// Parses a duration such as `90s`, `10m` or `1h`; a number alone is seconds.
fn duration(text: &str) -> Result<Duration, String> {
    let digits = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(digits);
    let scale = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        _ => 0,
    };
    match number.parse::<u64>() {
        Ok(number) if number > 0 && scale > 0 => {
            Ok(Duration::from_secs(number.saturating_mul(scale)))
        }
        _ => Err("expected a duration such as 90s, 10m or 1h".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_durations_in_seconds_minutes_and_hours() {
        assert_eq!(duration("90"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(duration("10m"), Ok(Duration::from_secs(600)));
        assert_eq!(duration("1h"), Ok(Duration::from_secs(3600)));
        for invalid in ["", "0s", "m", "10 m", "1.5h", "-1s", "10d"] {
            assert!(duration(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn operations_take_a_run_id_only_with_show_or_watch() {
        let cli = Cli::try_parse_from(["lmx", "op", "watch", "r1", "--output", "--json"])
            .expect("watch a run");
        let Some(Command::Op(OperationsArgs {
            command: Some(OperationsCommand::Watch { run, output }),
            ..
        })) = cli.command
        else {
            panic!("not a watch");
        };
        assert_eq!(run.id, "r1");
        assert!(output && run.output.json);
        for args in [
            &["op", "show", ""][..],
            &["op", "watch"],
            &["op", "show", "r1", "--output"],
            &["op", "--output"],
            &["op", "--json", "show", "r1"],
        ] {
            assert!(Cli::try_parse_from(["lmx"].into_iter().chain(args.iter().copied())).is_err());
        }
    }

    #[test]
    fn apply_takes_a_generation_or_a_cancel() {
        let cli = Cli::try_parse_from(["lmx", "apply", "-g", "g1", "--follow", "--json"])
            .expect("an apply");
        let Some(Command::Apply(args)) = cli.command else {
            panic!("not an apply");
        };
        assert_eq!(args.generation.as_deref(), Some("g1"));
        assert!(args.follow && args.output.json && args.command.is_none());

        let cli = Cli::try_parse_from(["lmx", "apply", "cancel", "--generation", "g1"])
            .expect("a cancel");
        let Some(Command::Apply(ApplyArgs {
            command: Some(ApplyCommand::Cancel(cancel)),
            ..
        })) = cli.command
        else {
            panic!("not a cancel");
        };
        assert_eq!(cancel.generation, "g1");

        assert!(Cli::try_parse_from(["lmx", "apply"]).is_err());
        assert!(Cli::try_parse_from(["lmx", "apply", "cancel"]).is_err());
        assert!(Cli::try_parse_from(["lmx", "status", "--wait", "converged"]).is_err());
        assert!(Cli::try_parse_from(["lmx", "status", "--timeout", "1m"]).is_err());
    }

    #[test]
    fn checks_ports_and_reads_logs_by_kind() {
        let cli = Cli::try_parse_from(["lmx", "net", "check", "8080", "--udp"]).expect("a check");
        let Some(Command::Net(NetCommand::Check(args))) = cli.command else {
            panic!("not a net check");
        };
        assert_eq!((args.port, args.udp), (8080, true));
        assert!(Cli::try_parse_from(["lmx", "net", "check", "0"]).is_err());
        assert!(Cli::try_parse_from(["lmx", "net", "check", "65536"]).is_err());

        let cli = Cli::try_parse_from(["lmx", "logs", "apply", "--previous"]).expect("logs");
        let Some(Command::Logs(args)) = cli.command else {
            panic!("not logs");
        };
        assert_eq!((args.kind, args.previous), (LogKind::Apply, true));
        assert!(Cli::try_parse_from(["lmx", "logs", "build"]).is_err());
    }

    #[test]
    fn dotfiles_show_the_links_or_link_them() {
        for args in [&["lmx", "dotfiles"][..], &["lmx", "dotfiles", "status"]] {
            let cli = Cli::try_parse_from(args).expect("a dotfiles status");
            let Some(Command::Dotfiles(dotfiles)) = cli.command else {
                panic!("not dotfiles");
            };
            assert!(
                matches!(dotfiles.command, None | Some(DotfilesCommand::Status)),
                "{args:?}"
            );
        }
        let cli =
            Cli::try_parse_from(["lmx", "dotfiles", "link", "--quiet"]).expect("a dotfiles link");
        let Some(Command::Dotfiles(DotfilesArgs {
            command: Some(DotfilesCommand::Link(link)),
        })) = cli.command
        else {
            panic!("not a dotfiles link");
        };
        assert!(link.quiet);
        assert!(Cli::try_parse_from(["lmx", "dotfiles", "--quiet"]).is_err());
        assert!(Cli::try_parse_from(["lmx", "dotfiles", "status", "--quiet"]).is_err());
        assert!(Cli::try_parse_from(["lmx", "dotfiles", "unlink"]).is_err());
    }

    #[test]
    fn the_short_status_takes_neither_json_nor_a_wait() {
        assert!(Cli::try_parse_from(["lmx", "status", "--short"]).is_ok());
        assert!(Cli::try_parse_from(["lmx", "status", "--short", "--json"]).is_err());
        let wait = [
            "lmx",
            "status",
            "--short",
            "--wait",
            "converged",
            "-g",
            "g1",
        ];
        assert!(Cli::try_parse_from(wait).is_err());
    }
}
