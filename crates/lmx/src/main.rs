//! # lmx
//!
//! Command of the LimaNix guest owner. Run it inside the VM; the LimaNix host runs it over
//! management SSH with `--json` and reads the
//! [host contract](https://github.com/limanix/lmx/blob/main/contract/README.md).
//!
//! | Command               | Kind   | Answers or does                                             |
//! |-----------------------|--------|-------------------------------------------------------------|
//! | `lmx help`            | facts  | the workspace and the commands inside the VM and on the Mac |
//! | `lmx help TOPIC`      | facts  | what a module gives you, from its help card                 |
//! | `lmx info`            | facts  | kernel, guest disk, shared folders and failed units         |
//! | `lmx welcome`         | caller | the summary an interactive shell shows when it starts       |
//! | `lmx status`          | facts  | generations, disk, interfaces, failed units, and `lmxd`     |
//! | `lmx op`              | owner  | list active operations, show one run or watch its progress  |
//! | `lmx doctor`          | facts  | findings about the configuration, `lmxd` and generations    |
//! | `lmx net check PORT`  | facts  | firewall rule, listener and process of a port               |
//! | `lmx net listeners`   | facts  | listening sockets, their processes and changes over time    |
//! | `lmx history`         | facts  | completed operations in the journal                        |
//! | `lmx logs KIND`       | facts  | journal output for the latest or a particular run          |
//! | `lmx version`         | facts  | the binary version and the host contract it speaks          |
//! | `lmx store reserve`   | owner  | room in the store before the host stops the VM, in `lmxd`   |
//! | `lmx apply -g G`      | owner  | builds generation G for the next boot, in `lmxd`            |
//! | `lmx apply cancel`    | owner  | stops the apply of a generation                             |
//! | `lmx clipboard copy`  | caller | copies standard input to the Mac clipboard                  |
//! | `lmx clipboard paste` | caller | prints the Mac clipboard, if the terminal allows reads      |
//! | `lmx session NAME`    | caller | opens a named session with the selected provider            |
//! | `lmx dotfiles`        | facts  | which dotfiles from the Mac are linked into the home        |
//! | `lmx dotfiles link`   | caller | links the dotfiles from the Mac into the home               |
//!
//! Facts are read in the caller's process with the caller's privileges and need no daemon. Owner
//! operations run only in the guest owner daemon `lmxd`; without it they fail with exit status 3.
//! `lmx status --wait converged -g G` is one too: it answers once `lmxd` reports generation G
//! settled after a restart. `lmx status --short` prints only what needs attention, for tmux and the
//! prompt, and never waits more than 200 ms. Caller commands act on the caller's terminal and
//! environment, and only the caller can run them. `lmx dotfiles link` runs only as the development
//! account, never as root: the links in its home must belong to it. Every interactive shell of the
//! account runs it with `--quiet` before it reads `~/.zshrc` or `~/.bashrc`.
//!
//! ## Other names
//!
//! Started under the name of a shell command it replaces, the binary runs that command. The
//! arguments, messages and exit statuses stay those of the replaced command.
//!
//! | Name                   | Runs                  |
//! |------------------------|-----------------------|
//! | `pbcopy`               | `lmx clipboard copy`  |
//! | `pbpaste`              | `lmx clipboard paste` |
//! | `limanix-session NAME` | `lmx session NAME`    |
//!
//! ## Test hooks
//!
//! Environment variables let tests point the binary at prepared files. The host never sets them by
//! accident: `sudo` drops all of them by default.
//!
//! | Variable            | Replaces                                                                  |
//! |---------------------|---------------------------------------------------------------------------|
//! | `LMX_CONFIG`        | [`lmx_model::CONFIG_PATH`], and [`lmx_model::HELP_PATH`] beside it        |
//! | `LMX_SYSTEM_ROOT`   | `/` for generation markers, the store path, `/proc` and the `lmxd` socket |
//! | `LMX_TTY_IN`        | `/dev/tty` for reading the terminal's clipboard reply                     |
//! | `LMX_TTY_OUT`       | `/dev/tty` for writing clipboard sequences                                |
//! | `LMX_PASTE_TIMEOUT` | the 10 seconds `pbpaste` waits for a reply, in seconds                    |
#![forbid(unsafe_code)]

mod apply;
mod checks;
mod cli;
mod clipboard;
mod doctor;
mod dotfiles;
mod findings;
mod format;
mod help;
mod history;
mod info;
mod layout;
mod listeners;
mod logs;
mod net;
mod operations;
mod output;
mod owner;
mod palette;
mod process;
#[cfg(test)]
mod reference;
mod session;
mod status;
mod store;
mod system;
mod version;
mod wait;
mod welcome;

use std::{
    env,
    ffi::{OsStr, OsString},
    io, iter,
    path::Path,
    process::ExitCode,
};

use clap::Parser;
use lmx_model::Protocol;

use crate::{
    cli::{
        ApplyArgs, ApplyCommand, Cli, ClipboardCommand, Command, DotfilesArgs, DotfilesCommand,
        NetCommand, StoreCommand,
    },
    system::System,
};

fn main() -> ExitCode {
    let mut arguments = env::args_os();
    let program = arguments.next().unwrap_or_default();
    let arguments: Vec<OsString> = arguments.collect();

    let result = match Path::new(&program).file_name().and_then(OsStr::to_str) {
        Some("pbcopy") if arguments.is_empty() => clipboard::copy(),
        Some("pbcopy") => Ok(output::usage(clipboard::COPY_USAGE)),
        Some("pbpaste") if arguments.is_empty() => clipboard::paste(),
        Some("pbpaste") => Ok(output::usage(clipboard::PASTE_USAGE)),
        Some("limanix-session") => Ok(match arguments.as_slice() {
            [name] => session::run(&System::from_environment().config, name),
            _ => output::usage(session::USAGE),
        }),
        _ => lmx(arguments),
    };

    match result {
        Ok(code) => code,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("lmx: {error}");
            ExitCode::from(output::FAILURE)
        }
    }
}

/// Runs `lmx` with the arguments after the program name.
fn lmx(mut arguments: Vec<OsString>) -> io::Result<ExitCode> {
    if let Some(first) = arguments.first_mut()
        && matches!(first.to_str(), Some("--help" | "-h"))
    {
        *first = OsString::from("help");
    }
    let cli = Cli::parse_from(iter::once(OsString::from("lmx")).chain(arguments));

    match cli.command {
        None => help::run(&System::from_environment(), None),
        Some(Command::Help(args)) => help::run(&System::from_environment(), args.topic.as_deref()),
        Some(Command::Info) => info::run(&System::from_environment()),
        Some(Command::Welcome) => welcome::run(&System::from_environment()),
        Some(Command::Status(args)) => status::run(&System::from_environment(), &args),
        Some(Command::Op(args)) => operations::run(&System::from_environment(), &args),
        Some(Command::Version(args)) => version::run(&args),
        Some(Command::Doctor(args)) => doctor::run(&System::from_environment(), &args),
        Some(Command::Net(NetCommand::Check(args))) => net::check(
            &System::from_environment(),
            args.port,
            if args.udp {
                Protocol::Udp
            } else {
                Protocol::Tcp
            },
            args.output.json,
        ),
        Some(Command::Net(NetCommand::Listeners(args))) => {
            listeners::run(&System::from_environment(), &args)
        }
        Some(Command::History(args)) => history::run(&System::from_environment(), &args),
        Some(Command::Logs(args)) => logs::run(
            &System::from_environment(),
            args.kind,
            args.previous,
            args.run.as_deref(),
        ),
        Some(Command::Store(StoreCommand::Reserve(args))) => {
            store::reserve(&System::from_environment(), &args)
        }
        Some(Command::Apply(ApplyArgs {
            command: Some(ApplyCommand::Cancel(args)),
            ..
        })) => apply::cancel(
            &System::from_environment(),
            &args.generation,
            args.output.json,
        ),
        Some(Command::Apply(args)) => apply::run(
            &System::from_environment(),
            args.generation.as_deref().unwrap_or_default(),
            args.follow,
            args.output.json,
        ),
        Some(Command::Clipboard(ClipboardCommand::Copy)) => clipboard::copy(),
        Some(Command::Clipboard(ClipboardCommand::Paste)) => clipboard::paste(),
        Some(Command::Session(args)) => {
            Ok(session::run(&System::from_environment().config, &args.name))
        }
        Some(Command::Dotfiles(DotfilesArgs {
            command: Some(DotfilesCommand::Link(args)),
        })) => dotfiles::link(&System::from_environment(), args.quiet),
        Some(Command::Dotfiles(_)) => dotfiles::status(&System::from_environment()),
    }
}
