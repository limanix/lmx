//! Records of `lmxd` tasks in the system journal, read with `journalctl -o json`.

use std::{path::Path, time::Duration};

use lmx_model::{RunSummary, valid_run_id};
use serde_json::Value;

use crate::{FactError, command};

/// Longest wait for `journalctl`; a long build writes many records.
const TIMEOUT: Duration = Duration::from_secs(10);

/// A log query needs the message and the fields used to identify the latest task of a boot.
const LOG_FIELDS: &str = "--output-fields=MESSAGE,LMX_TASK,LMX_GENERATION,_PID";

/// One record of an `lmxd` task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// Task that wrote it, such as `system-apply-3`; empty for an event outside a task.
    pub task: String,
    /// Process that wrote it; a restarted `lmxd` numbers its tasks from 1 again.
    pub pid: u32,
    /// Generation of an apply, when the record names one.
    pub generation: Option<String>,
    /// The line or event.
    pub message: String,
    /// When it was written, in microseconds since the Unix epoch.
    pub time: u64,
}

/// Which boot to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boot {
    /// The running boot.
    Current,
    /// The boot before it, such as the one that built the running generation.
    Previous,
}

/// Records of the task kind `kind` in `boot`, in the order they were written, and whether the
/// journal of the system was readable to the caller.
pub fn records(
    journalctl: &Path,
    kind: &str,
    boot: Boot,
) -> Result<(Vec<Record>, bool), FactError> {
    let boot = match boot {
        Boot::Current => "-b0",
        Boot::Previous => "-b-1",
    };
    log_records(
        journalctl,
        &[LOG_FIELDS, boot, "_UID=0", &format!("LMX_KIND={kind}")],
    )
}

/// Output from a specific run, in journal order across all retained boots.
pub fn by_run(
    journalctl: &Path,
    kind: &str,
    run_id: &str,
) -> Result<(Vec<Record>, bool), FactError> {
    if !valid_run_id(run_id) {
        return Err(FactError::Parse {
            what: "run ID",
            detail: "invalid run ID".into(),
        });
    }
    log_records(
        journalctl,
        &[
            LOG_FIELDS,
            "_UID=0",
            &format!("LMX_KIND={kind}"),
            &format!("LMX_RUN_ID={run_id}"),
        ],
    )
}

/// Decodes the output of either log selection.
fn log_records(journalctl: &Path, selection: &[&str]) -> Result<(Vec<Record>, bool), FactError> {
    let (output, readable) = query(journalctl, selection)?;
    Ok((parse(&String::from_utf8_lossy(&output)), readable))
}

/// The most recent completions, newest first across retained boots. The journal applies the
/// limit to matching summaries only, without loading process output.
pub fn history(
    journalctl: &Path,
    kind: Option<&str>,
    limit: usize,
) -> Result<(Vec<RunSummary>, bool), FactError> {
    let limit = format!("--lines={limit}");
    let filter = kind.map(|kind| format!("LMX_KIND={kind}"));
    let mut args = vec![
        "--output-fields=LMX_RUN_ID,LMX_KIND,LMX_SUMMARY",
        "--reverse",
        &limit,
        "_UID=0",
        "LMX_EVENT=finished",
    ];
    if let Some(filter) = &filter {
        args.push(filter);
    }
    let (output, readable) = query(journalctl, &args)?;
    let runs = String::from_utf8_lossy(&output)
        .lines()
        .filter_map(summary)
        .collect();
    Ok((runs, readable))
}

/// Only complete summaries matching their journal identity count as finished operations.
fn summary(line: &str) -> Option<RunSummary> {
    let record: Value = serde_json::from_str(line).ok()?;
    let run: RunSummary = serde_json::from_str(&text(&record["LMX_SUMMARY"])?).ok()?;
    (run.state.is_terminal()
        && valid_run_id(&run.run_id)
        && text(&record["LMX_RUN_ID"])? == run.run_id
        && text(&record["LMX_KIND"])? == run.kind)
        .then_some(run)
}

/// Reads selected fields, preserving journalctl's distinction between a missing boot and
/// insufficient permissions, even on successful exit.
fn query(journalctl: &Path, selection: &[&str]) -> Result<(Vec<u8>, bool), FactError> {
    let mut args = vec!["-o", "json", "--no-pager", "--all"];
    args.extend_from_slice(selection);
    let (output, errors) = match command::output_and_errors(journalctl, &args, TIMEOUT) {
        Err(FactError::Command { stderr, .. }) if unreadable(&stderr) => {
            return Ok((Vec::new(), false));
        }
        Err(FactError::Command { stderr, .. }) if missing_boot(&stderr) => {
            return Ok((Vec::new(), true));
        }
        answer => answer?,
    };
    Ok((output, !unreadable(&errors)))
}

/// Whether journalctl says on standard error that the caller cannot see the system's messages.
fn unreadable(errors: &str) -> bool {
    errors.contains("not seeing messages") || errors.contains("insufficient permissions")
}

/// Whether journalctl says that the journal does not have the requested boot.
fn missing_boot(errors: &str) -> bool {
    errors.contains("No journal boot entry") || errors.contains("No such boot ID")
}

/// Parses `journalctl -o json` output, one object per line; lines that are not objects are skipped.
pub fn parse(output: &str) -> Vec<Record> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|record| Record {
            task: text(&record["LMX_TASK"]).unwrap_or_default(),
            pid: text(&record["_PID"])
                .and_then(|pid| pid.parse().ok())
                .unwrap_or(0),
            generation: text(&record["LMX_GENERATION"]).filter(|generation| !generation.is_empty()),
            message: text(&record["MESSAGE"]).unwrap_or_default(),
            time: text(&record["__REALTIME_TIMESTAMP"])
                .and_then(|time| time.parse().ok())
                .unwrap_or(0),
        })
        .collect()
}

/// A field value: journalctl writes text as a string and other data as an array of bytes.
fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(bytes) => {
            let bytes: Option<Vec<u8>> = bytes
                .iter()
                .map(|byte| byte.as_u64().and_then(|byte| u8::try_from(byte).ok()))
                .collect();
            Some(String::from_utf8_lossy(&bytes?).into_owned())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_task_records_with_text_and_bytes() {
        let output = concat!(
            r#"{"MESSAGE":"building the system configuration...","_PID":"812","LMX_TASK":"system-apply-3","__REALTIME_TIMESTAMP":"1791374400000000"}"#,
            "\n",
            r#"{"MESSAGE":[104,105,255],"_PID":"812","LMX_TASK":"system-apply-3","__REALTIME_TIMESTAMP":"1791374400000001"}"#,
            "\n",
            r#"{"MESSAGE":"built the generation","_PID":"812","LMX_TASK":"system-apply-3","LMX_GENERATION":"g2","__REALTIME_TIMESTAMP":"1791374400000002"}"#,
            "\n-- No entries --\n",
        );
        let records = parse(output);
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].pid, 812);
        assert_eq!(records[1].message, "hi\u{fffd}");
        assert_eq!(records[2].generation.as_deref(), Some("g2"));
        assert_eq!(records[2].time, 1_791_374_400_000_002);
    }

    #[test]
    fn only_reads_finished_operations_with_the_same_journal_identity() {
        let id = "0123456789abcdef00000001";
        let mut run = serde_json::json!({
            "run_id": id, "kind": "StoreCollect", "task": "store-collect-1",
            "started_at": 123, "duration_ms": 45, "state": "success"
        });
        let mut record = serde_json::json!({
            "LMX_RUN_ID": id, "LMX_KIND": "StoreCollect", "LMX_SUMMARY": run.to_string()
        });
        assert_eq!(summary(&record.to_string()).unwrap().duration_ms, 45);
        record["LMX_SUMMARY"] = Value::from(run.to_string().into_bytes());
        assert_eq!(summary(&record.to_string()).unwrap().run_id, id);
        record["LMX_KIND"] = "StoreRoots".into();
        assert!(summary(&record.to_string()).is_none());
        record["LMX_KIND"] = "StoreCollect".into();
        record["LMX_RUN_ID"] = "0123456789abcdef00000002".into();
        assert!(summary(&record.to_string()).is_none());
        record["LMX_RUN_ID"] = id.into();
        run["state"] = "running".into();
        record["LMX_SUMMARY"] = run.to_string().into();
        assert!(summary(&record.to_string()).is_none());
        assert!(summary("{}").is_none());
        assert!(summary("-- No entries --").is_none());
    }

    #[test]
    fn tells_an_unreadable_journal_from_a_missing_boot() {
        assert!(unreadable(
            "No journal files were opened due to insufficient permissions."
        ));
        assert!(unreadable(
            "Hint: You are currently not seeing messages from other users and the system."
        ));
        assert!(missing_boot(
            "No journal boot entry found for the specified boot (-1)."
        ));
        assert!(!unreadable(
            "Failed to open the journal: Input/output error"
        ));
    }
}
