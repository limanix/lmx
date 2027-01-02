//! Read-only operation queries. A watch reports the run's outcome as data, including a failed
//! or cancelled run. Its exit status tells the caller whether the watch itself succeeded.

use std::{
    io::{self, Write},
    process::ExitCode,
};

use lmx_model::{Envelope, OutputStream, RunSummary, WatchEvent};

use crate::{
    cli::{OperationsArgs, OperationsCommand},
    layout, logs, output, owner,
    system::System,
};

/// Runs `lmx op`, `lmx op show` or `lmx op watch`.
pub(crate) fn run(system: &System, args: &OperationsArgs) -> io::Result<ExitCode> {
    let socket = system.owner_socket();
    match &args.command {
        None => {
            let json = args.output.json;
            let list = match owner::operations(&socket, "") {
                Ok(list) => list,
                Err(error) => return owner::report(error, json),
            };
            if json {
                output::write_json(&Envelope::success(list))?;
            } else {
                output::write_text(&table(&list.operations))?;
            }
        }
        Some(OperationsCommand::Show(run)) => {
            let json = run.output.json;
            let list = match owner::operations(&socket, &run.id) {
                Ok(list) => list,
                Err(error) => return owner::report(error, json),
            };
            match list.operations.as_slice() {
                [operation] if operation.run_id == run.id => {
                    if json {
                        output::write_json(&Envelope::success(operation))?;
                    } else {
                        output::write_text(&details(operation))?;
                    }
                }
                _ => {
                    return owner::report(
                        owner::CallError::Failed("lmxd did not return the requested run".into()),
                        json,
                    );
                }
            }
        }
        Some(OperationsCommand::Watch { run, output }) => {
            let json = run.output.json;
            let result = owner::watch(&socket, &run.id, *output, |event| {
                if json {
                    output::write_json_line(&event)
                } else {
                    write_event(event)
                }
            });
            match result {
                Ok(operation) if json => output::write_json(&Envelope::success(operation))?,
                Ok(operation) => output::write_text(&progress(&operation))?,
                Err(error) => return owner::report(error, json),
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Active runs, with the full ID needed to show or watch one.
fn table(operations: &[RunSummary]) -> String {
    let Some(width) = operations.iter().map(|run| run.run_id.len()).max() else {
        return "No active operations.\n".into();
    };
    let mut text = format!(
        "{:<width$}  {:<14}  {:<7}  {:<11}  ELAPSED\n",
        "ID", "OPERATION", "STATE", "STEP"
    );
    for run in operations {
        text.push_str(&format!(
            "{:<width$}  {:<14}  {:<7}  {:<11}  {}\n",
            run.run_id,
            run.kind,
            run.state.as_str(),
            run.step.map_or("-", |step| step.as_str()),
            duration(run.duration_ms)
        ));
    }
    text
}

/// All the fields known for one run.
fn details(run: &RunSummary) -> String {
    let mut rows = vec![
        ("ID", run.run_id.clone()),
        ("Operation", run.kind.clone()),
        ("Task", run.task.clone()),
        ("State", run.state.as_str().to_owned()),
    ];
    if let Some(generation) = &run.generation {
        rows.push(("Generation", generation.clone()));
    }
    if let Some(step) = run.step {
        rows.push(("Step", step.as_str().to_owned()));
    }
    rows.push(("Started", logs::utc(run.started_at.saturating_mul(1000))));
    rows.push(("Duration", duration(run.duration_ms)));
    if let Some(code) = &run.error_code {
        rows.push(("Error", code.as_str().to_owned()));
    }
    if let Some(code) = run.exit_code {
        rows.push(("Exit code", code.to_string()));
    }
    layout::rows(&rows, 14)
}

/// A state change or final result in the output of a watch.
fn progress(run: &RunSummary) -> String {
    let mut parts = vec![run.run_id.as_str(), &run.kind];
    if let Some(generation) = &run.generation {
        parts.push(generation);
    }
    parts.push(run.state.as_str());
    if let Some(step) = run.step {
        parts.push(step.as_str());
    }
    if let Some(code) = &run.error_code {
        parts.push(code.as_str());
    }
    let exit = run
        .exit_code
        .map_or_else(String::new, |code| format!("  exit {code}"));
    format!(
        "{}{exit}  {}\n",
        parts.join("  "),
        duration(run.duration_ms)
    )
}

/// Preserve each output line's stream in text mode.
fn write_event(event: WatchEvent) -> io::Result<()> {
    match event {
        WatchEvent::Snapshot { operation } => output::write_text(&progress(&operation)),
        WatchEvent::Output {
            stream,
            mut line,
            truncated,
        } => {
            if truncated {
                line.push_str(" …");
            }
            match stream {
                OutputStream::Stdout => {
                    line.push('\n');
                    output::write_text(&line)
                }
                OutputStream::Stderr => writeln!(io::stderr().lock(), "{line}"),
            }
        }
        WatchEvent::Lagged { skipped } => {
            writeln!(io::stderr().lock(), "lmx: skipped {skipped} updates")
        }
    }
}

/// Elapsed time in compact units for live and historical runs.
pub(crate) fn duration(ms: u64) -> String {
    let seconds = ms / 1000;
    match seconds {
        0 => format!("{ms}ms"),
        1..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3600, seconds / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmx_model::{ApplyPhase, ErrorCode, RunState};

    #[test]
    fn shows_the_full_id_and_explains_a_failed_run() {
        let mut run = RunSummary {
            run_id: "0123456789abcdef00000001".into(),
            task: "system-apply-1".into(),
            kind: "SystemApply".into(),
            generation: Some("g2".into()),
            state: RunState::Running,
            step: Some(ApplyPhase::Build),
            started_at: 1_791_364_323_000,
            duration_ms: 63_234,
            error_code: None,
            exit_code: None,
        };
        let active = table(std::slice::from_ref(&run));
        assert!(active.contains(&run.run_id));
        assert!(active.contains("build"));
        run.state = RunState::Failed;
        run.error_code = Some(ErrorCode::ApplyBuildFailed);
        run.exit_code = Some(17);
        let text = details(&run);
        assert!(text.contains("2026-10-07 09:12:03 UTC"));
        assert!(text.contains("apply.build_failed"));
        assert_eq!(
            progress(&run),
            "0123456789abcdef00000001  SystemApply  g2  failed  build  apply.build_failed  exit 17  1m 3s\n",
        );
    }

    #[test]
    fn shows_subsecond_and_long_runs() {
        assert_eq!(duration(95), "95ms");
        assert_eq!(duration(59_980), "59s");
        assert_eq!(duration(60_000), "1m 0s");
        assert_eq!(duration(4_500_000), "1h 15m");
    }
}
