//! `lmx history`: finished operations retained by the journal, even when `lmxd` is offline.

use std::{io, process::ExitCode};

use lmx_facts::journal;
use lmx_model::{Envelope, ErrorBody, ErrorCode, RunList, RunSummary};

use crate::{
    cli::{HistoryArgs, LogKind},
    logs::utc,
    operations::duration,
    output,
    system::System,
};

/// Lists matching operations in completion order, newest first.
pub(crate) fn run(system: &System, args: &HistoryArgs) -> io::Result<ExitCode> {
    let kind = args.kind.map(LogKind::task_kind);
    let json = args.output.json;
    let operations = match journal::history(&system.journalctl(), kind, args.limit) {
        Ok((runs, false)) if runs.is_empty() => {
            return output::failure(
                json,
                ErrorBody {
                    code: ErrorCode::PermissionDenied,
                    message: "The system journal is not readable. Run sudo lmx history.".into(),
                    details: Default::default(),
                },
                output::FAILURE,
            );
        }
        Ok((runs, _)) => runs,
        Err(error) => {
            return output::failure(
                json,
                ErrorBody {
                    code: ErrorCode::JournalUnavailable,
                    message: format!("The journal cannot be read: {error}"),
                    details: Default::default(),
                },
                output::FAILURE,
            );
        }
    };
    if json {
        output::write_json(&Envelope::success(RunList { operations }))?;
    } else {
        output::write_text(&render(&operations))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Show the full ID on each row so it can be passed directly to `lmx logs KIND --run ID`.
fn render(runs: &[RunSummary]) -> String {
    if runs.is_empty() {
        return "No matching operations in the journal.\n".into();
    }
    let mut text = String::from(
        "STARTED                  OPERATION       GENERATION    RESULT     DURATION  RUN ID\n",
    );
    for run in runs {
        text.push_str(&format!(
            "{}  {:<14}  {:<12}  {:<9}  {:<8}  {}\n",
            utc(run.started_at.saturating_mul(1000)),
            run.kind,
            run.generation.as_deref().unwrap_or("-"),
            run.state.as_str(),
            duration(run.duration_ms),
            run.run_id,
        ));
    }
    text
}
