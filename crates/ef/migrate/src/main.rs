//! `webx-ef-migrate` command-line entry point.
//!
//! Hand-written argument parsing (no extra CLI dependency). The binary wraps
//! [`rust_webx_ef_migrate::run`]: `check` is the default subcommand, and the
//! apply path is gated by the same read-only evaluation. Connection strings
//! are accepted on the command line but never printed to stdout/stderr.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;

use rust_webx_ef_migrate::{
    DialectKind, MigrateCommand, MigrateError, MigrateReport, MigrateRequest, MigrateStatus,
    OutputFormat,
};

const HELP: &str = "\
webx-ef-migrate — evaluate and apply rust-ef migrations (check first, apply gated)

Usage:
  webx-ef-migrate [check|apply] [options]

Commands:
  check     Evaluate pending migrations and drift without writing to the database (default).
  apply     Apply pending migrations after the gate evaluation passes.

Options:
  --dialect <sqlite|postgres|mysql>   Target database dialect (required).
  --database <url|path>               Connection string or SQLite file path (required).
  --dir <path>                        Migration directory with {id}/up.sql + down.sql (required).
  --format <text|json>                Output format (default: text).
  --allow-drift                       Apply may proceed despite reported drift.
  -h, --help                          Show this help.

Exit codes:
  0  up-to-date, or apply succeeded
  1  check found pending migrations or drift; apply gated by drift, or execution failed
  2  usage, configuration, or connection error
";

#[tokio::main]
async fn main() -> ExitCode {
    ExitCode::from(run().await as u8)
}

async fn run() -> i32 {
    let args: Vec<String> = env::args().skip(1).collect();
    let request = match parse_args(&args) {
        Ok(request) => request,
        Err(error) => {
            print_error(&error, guess_format(&args));
            return error.exit_code();
        }
    };

    match rust_webx_ef_migrate::run(&request).await {
        Ok(report) => {
            print_report(&report, request.format);
            exit_code_for(&report)
        }
        Err(error) => {
            print_error(&error, request.format);
            error.exit_code()
        }
    }
}

/// Parsed command-line options.
struct CliOptions {
    command: MigrateCommand,
    dialect: Option<DialectKind>,
    database: Option<String>,
    dir: Option<PathBuf>,
    format: OutputFormat,
    allow_drift: bool,
}

fn parse_args(args: &[String]) -> Result<MigrateRequest, MigrateError> {
    let mut options = CliOptions {
        command: MigrateCommand::Check,
        dialect: None,
        database: None,
        dir: None,
        format: OutputFormat::Text,
        allow_drift: false,
    };
    let mut command_seen = false;

    let mut index = 0usize;
    while let Some(token) = args.get(index) {
        match token.as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            "--dialect" => {
                let value = next_value(args, &mut index, token)?;
                options.dialect = Some(DialectKind::from_str(value)?);
            }
            "--database" => {
                let value = next_value(args, &mut index, token)?;
                options.database = Some(value.to_string());
            }
            "--dir" => {
                let value = next_value(args, &mut index, token)?;
                options.dir = Some(PathBuf::from(value));
            }
            "--format" => {
                let value = next_value(args, &mut index, token)?;
                options.format = OutputFormat::from_str(value)?;
            }
            "--allow-drift" => options.allow_drift = true,
            _ if token.starts_with("--") => {
                return Err(MigrateError::Usage(format!("unknown option '{token}'")));
            }
            _ => {
                if command_seen {
                    return Err(MigrateError::Usage(format!(
                        "unexpected positional argument '{token}'"
                    )));
                }
                command_seen = true;
                options.command = match token {
                    value if value == "check" => MigrateCommand::Check,
                    value if value == "apply" => MigrateCommand::Apply,
                    other => {
                        return Err(MigrateError::Usage(format!(
                            "unknown command '{other}' (expected 'check' or 'apply')"
                        )))
                    }
                };
            }
        }
        index += 1;
    }

    let dialect = options
        .dialect
        .ok_or_else(|| MigrateError::Usage("missing required option --dialect".to_string()))?;
    let database = options
        .database
        .ok_or_else(|| MigrateError::Usage("missing required option --database".to_string()))?;
    let dir = options
        .dir
        .ok_or_else(|| MigrateError::Usage("missing required option --dir".to_string()))?;

    Ok(MigrateRequest {
        command: options.command,
        dialect,
        dir,
        database,
        format: options.format,
        allow_drift: options.allow_drift,
    })
}

fn next_value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
) -> Result<&'a str, MigrateError> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| MigrateError::Usage(format!("missing value for option '{flag}'")))
}

/// Best-effort format guess for usage errors raised before parsing completes.
fn guess_format(args: &[String]) -> OutputFormat {
    let mut index = 0;
    while let Some(token) = args.get(index) {
        if token == "--format" {
            if let Some(value) = args.get(index + 1) {
                if let Ok(format) = OutputFormat::from_str(value) {
                    return format;
                }
            }
        }
        index += 1;
    }
    OutputFormat::Text
}

fn exit_code_for(report: &MigrateReport) -> i32 {
    match report.status {
        MigrateStatus::UpToDate | MigrateStatus::Applied => 0,
        MigrateStatus::Pending | MigrateStatus::Drift | MigrateStatus::Failed => 1,
    }
}

fn print_report(report: &MigrateReport, format: OutputFormat) {
    match format {
        OutputFormat::Json => {
            let line = serde_json::to_string(report).unwrap_or_else(|_| {
                "{\"status\":\"error\",\"error\":\"report serialization failed\"}".to_string()
            });
            println!("{line}");
        }
        OutputFormat::Text => print_text_report(report),
    }
}

fn print_text_report(report: &MigrateReport) {
    println!("status: {}", report.status);
    println!("dialect: {}", report.dialect);
    println!("checked: {}", report.checked);
    println!("pending: {}", list_or_none(&report.pending));
    println!("applied: {}", list_or_none(&report.applied));
    if report.drift.is_empty() {
        println!("drift: (none)");
    } else {
        println!("drift:");
        for item in &report.drift {
            println!("  - [{}] {}: {}", item.kind, item.id, item.reason);
        }
    }
}

fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "(none)".to_string()
    } else {
        items.join(", ")
    }
}

fn print_error(error: &MigrateError, format: OutputFormat) {
    match format {
        OutputFormat::Json => {
            let body = serde_json::json!({
                "status": "error",
                "kind": error.kind(),
                "error": error.to_string(),
            });
            println!("{body}");
        }
        OutputFormat::Text => eprintln!("error: {error}"),
    }
}
