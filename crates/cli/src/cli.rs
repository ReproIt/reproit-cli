//! Arguments and dispatch. `reproit <id>` is a replay, so a first argument that looks like a
//! capture ID goes to the replay parser and anything else goes to the subcommand parser.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use reproit_engine::printable;
use reproit_record::{CaptureId, TraceId};
use serde_json::{Value, json};

use crate::answers::{AnswerArgs, AnswerFlags};
use crate::commands::{self, Done, KeepMode, Scope};
use crate::export::{self, file};
use crate::project::{Project, parse_id};
use crate::select::{Route, Shard};
use crate::{bugreport, check, config, create, init, mcp, record, show, system, values};

/// The exit code for config, key, capture, and app start errors.
pub const EXIT_ERROR: i32 = 2;

#[derive(Debug, Parser)]
#[command(
    name = "reproit",
    version,
    about = "Record failed requests in production and replay them offline.",
    after_help = "Replay a capture: reproit <id> [--answer <call_key> <file.json>]... [--json]\n\
                  Replay an exported file: reproit <file.cap> [--json] [-- <cmd>...]\n\
                  Answer inline: reproit <id> --answer '<call_key>=<json>'\n\
                  Answer inline, two arguments: reproit <id> --answer <call_key> '<json>'\n\
                  Many answers: reproit <id> --answers map.json (a {\"<call_key>\": <answer>} object)\n\
                  The second --answer argument is a file when the path exists, else inline JSON when\n\
                  it starts with {, [, \", a digit, -, true, false, or null. Put --answer after the ID.\n\
                  Flip a flag in replay: reproit <id> --value <name>=<json>\n\
                  Step through in a debugger: reproit <id> --debug [-- <cmd>...]\n\
                  Keep it with answers: reproit keep <id> --answer <call_key> <file.json>\n\
                  Update a kept check: reproit keep --update <id> --answer <call_key> <file.json>"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Create .reproit/ with a config, a dev key, and an HTTPS interception CA.
    Init {
        /// Replace an existing config (the key is never replaced).
        #[arg(long)]
        force: bool,
        /// Send captures to Repro It Cloud: set `[sink]` to this URL (default: the hosted one).
        #[arg(
            long,
            value_name = "URL",
            num_args = 0..=1,
            default_missing_value = config::CLOUD_URL
        )]
        cloud: Option<String>,
        /// The app argv to put in the config.
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Record mode: run the proxies and the app (the argv after `--`, else `[app] command`).
    Proxy {
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// List captures, newest first.
    #[command(alias = "bugs")]
    List {
        /// Only the captures kept as checks in .reproit/checks.
        #[arg(long, conflicts_with = "all")]
        kept: bool,
        /// The sink captures and the kept checks. Kept ones are marked.
        #[arg(long)]
        all: bool,
        /// Only success checks (happy paths kept as regression checks).
        #[arg(long)]
        success: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show what a capture recorded: the request, and each call with its database rows or reply.
    #[command(alias = "inspect")]
    Show {
        id: String,
        /// Show every row, every call, and the whole of long texts.
        #[arg(long)]
        full: bool,
        #[arg(long)]
        json: bool,
    },
    /// Replay a capture or a trace and keep it as a check if it is fixed.
    Keep {
        id: String,
        /// A display name for the kept check or trace. Empty clears it. Commands take the ID.
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        answer: AnswerFlags,
        /// Keep the check with this JSON as every `record_value` read of NAME.
        #[arg(long = "value", value_name = "NAME=JSON", value_parser = values::parse)]
        values: Vec<(String, Value)>,
        /// Add the answers to the kept check (not the sink capture). Same keys are replaced.
        #[arg(long)]
        update: bool,
        /// A service of the system as name=path[:command] (default: .reproit/system.toml).
        #[arg(long = "service")]
        services: Vec<String>,
    },
    /// Replay every kept check and kept trace, or the Cloud success baseline.
    #[command(
        after_help = "Exit codes: 0 pass, 1 regression, 3 diverged (no regression), 2 error."
    )]
    Check {
        #[arg(long)]
        json: bool,
        /// Send the results to Repro It Cloud (always on with `[sink] kind = "cloud"`).
        #[arg(long)]
        report: bool,
        /// Also diff the response and writes of bug checks (success checks always are).
        #[arg(long)]
        diff: bool,
        /// Print a GitHub step summary instead of lines.
        #[arg(long)]
        markdown: bool,
        #[arg(long = "service")]
        services: Vec<String>,
        /// Replay with this JSON as every `record_value` read of NAME (e.g. a flipped flag).
        #[arg(long = "value", value_name = "NAME=JSON", value_parser = values::parse)]
        values: Vec<(String, Value)>,
        #[command(flatten)]
        answer: AnswerFlags,
        /// Replay the rolling success baseline of this service from Repro It Cloud instead of
        /// the kept checks.
        #[arg(long)]
        from_cloud: bool,
        /// With --from-cloud: replay at most this many baseline captures (1 to 200).
        #[arg(long, requires = "from_cloud", value_parser = clap::value_parser!(u16).range(1..=200))]
        limit: Option<u16>,
        /// Replay this many checks at once (1 to 16). The output keeps the check order.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=16))]
        jobs: u8,
        /// Replay many captures in one app process for each job. Each result that is not a
        /// complete pass still comes from a new process.
        #[arg(long)]
        warm: bool,
        /// Run only part I of N parts of the checks, such as 1/4, to split them over CI jobs.
        #[arg(long, value_name = "I/N", conflicts_with = "from_cloud")]
        shard: Option<Shard>,
        /// Run only the captures of this route, such as 'GET /orders/*' or '/orders/**', and
        /// every kept trace.
        #[arg(long = "route", value_name = "[METHOD ]/PATH")]
        routes: Vec<Route>,
    },
    /// Replay one request across services: every capture with this trace ID.
    Trace {
        id: String,
        #[arg(long = "service")]
        services: Vec<String>,
        #[command(flatten)]
        answer: AnswerFlags,
        /// Replay with this JSON as every `record_value` read of NAME (e.g. a flipped flag).
        #[arg(long = "value", value_name = "NAME=JSON", value_parser = values::parse)]
        values: Vec<(String, Value)>,
        #[arg(long)]
        json: bool,
    },
    /// Author a capture from a JSON spec. Replay must reproduce the failure before it is sealed.
    Create {
        /// The spec file, or - for stdin.
        spec: String,
        /// A success check: sealed only when replay answers 2xx with no failed assert.
        #[arg(long)]
        success: bool,
        /// A display name; it replaces `name` in the spec.
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Set the display name of a kept check or trace (and in Cloud with the cloud sink). "" clears.
    Rename { id: String, name: String },
    /// Delete a capture from the sink (also from Repro It Cloud) and from the kept checks.
    Remove {
        id: String,
        /// Delete only the kept check. The capture stays in the sink.
        #[arg(long)]
        kept_only: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print a report for a GitHub issue: versions, settings, and counters, without app data.
    Bugreport {
        /// Add the shape of this capture or exported file: its messages and SQL, without values.
        capture_id: Option<String>,
        /// Write the report to this file.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
    },
    /// Write a capture as a file to share: no key, synthetic values, and verified by a replay.
    Export {
        id: String,
        /// The file to write (default: <id>.cap). Its name ends with .cap, .cap.txt, or .cap.json.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Keep the values of this column or field (repeatable). They become public.
        #[arg(long = "keep-column", value_name = "NAME")]
        keep_columns: Vec<String>,
        /// Keep this exact value (repeatable). It becomes public.
        #[arg(long = "keep-value", value_name = "VALUE", allow_hyphen_values = true)]
        keep_values: Vec<String>,
        /// Do not replay the file to check that it still fails.
        #[arg(long)]
        no_verify: bool,
        #[arg(long)]
        json: bool,
    },
    /// Serve the tools over MCP on stdio.
    Mcp,
}

#[derive(Debug, Parser)]
#[command(name = "reproit")]
struct ReplayArgs {
    id: String,
    #[command(flatten)]
    flags: ReplayFlags,
    #[arg(last = true, requires = "debug")]
    argv: Vec<String>,
}

/// `reproit <file.cap>`. The file never names an app command, so the user can give one.
#[derive(Debug, Parser)]
#[command(name = "reproit")]
struct FileArgs {
    file: PathBuf,
    #[command(flatten)]
    flags: ReplayFlags,
    #[arg(last = true)]
    argv: Vec<String>,
}

#[derive(Debug, clap::Args)]
struct ReplayFlags {
    #[command(flatten)]
    answer: AnswerFlags,
    /// Replay with this JSON as every `record_value` read of NAME (e.g. a flipped flag).
    #[arg(long = "value", value_name = "NAME=JSON", value_parser = values::parse)]
    values: Vec<(String, Value)>,
    #[arg(long)]
    json: bool,
    /// Also diff the response and writes against the capture.
    #[arg(long)]
    diff: bool,
    /// For a debugger: no time limits, and the app gets the terminal. A command after `--`
    /// replaces `[app] command`.
    #[arg(long)]
    debug: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Invocation {
    Command(Command),
    Replay {
        id: CaptureId,
        answers: AnswerArgs,
        values: Vec<(String, Value)>,
        json: bool,
        diff: bool,
        /// `--debug`, with the command that replaces `[app] command` (empty: keep it).
        debug: Option<Vec<String>>,
    },
    /// The replay of an exported file.
    File {
        path: PathBuf,
        answers: AnswerArgs,
        values: Vec<(String, Value)>,
        json: bool,
        diff: bool,
        debug: bool,
        argv: Vec<String>,
    },
}

/// Parses the full argv, program name first.
///
/// # Errors
/// The arguments do not parse, or help or the version was asked for.
pub fn parse(args: &[String]) -> Result<Invocation, clap::Error> {
    let id = args.get(1).and_then(|a| CaptureId::try_from(a.clone()).ok());
    let Some(id) = id else {
        if args.get(1).is_some_and(|arg| !arg.starts_with('-') && file::is_path(arg)) {
            let FileArgs { file: path, flags, argv } = FileArgs::try_parse_from(args)?;
            let answers = flags.answer.resolve().map_err(|e| usage_error(&e))?;
            let ReplayFlags { values, json, diff, debug, .. } = flags;
            return Ok(Invocation::File { path, answers, values, json, diff, debug, argv });
        }
        let cli = Cli::try_parse_from(args)?;
        if let Some(flags) = cli.command.answer_flags() {
            flags.resolve().map_err(|e| usage_error(&e))?;
        }
        return Ok(Invocation::Command(cli.command));
    };
    let ReplayArgs { flags, argv, .. } = ReplayArgs::try_parse_from(args)?;
    let answers = flags.answer.resolve().map_err(|e| usage_error(&e))?;
    let debug = flags.debug.then_some(argv);
    let ReplayFlags { values, json, diff, .. } = flags;
    Ok(Invocation::Replay { id, answers, values, json, diff, debug })
}

fn usage_error(err: &anyhow::Error) -> clap::Error {
    Cli::command().error(clap::error::ErrorKind::ValueValidation, format!("{err:#}"))
}

impl Command {
    fn answer_flags(&self) -> Option<&AnswerFlags> {
        match self {
            Self::Keep { answer, .. } | Self::Check { answer, .. } | Self::Trace { answer, .. } => {
                Some(answer)
            }
            _ => None,
        }
    }
}

/// Runs a parsed invocation and returns the process exit code.
#[must_use]
pub fn run(invocation: Invocation) -> i32 {
    let json = matches!(
        &invocation,
        Invocation::Replay { json: true, .. }
            | Invocation::File { json: true, .. }
            | Invocation::Command(
                Command::List { json: true, .. }
                    | Command::Show { json: true, .. }
                    | Command::Check { json: true, .. }
                    | Command::Trace { json: true, .. }
                    | Command::Create { json: true, .. }
                    | Command::Remove { json: true, .. }
                    | Command::Export { json: true, .. }
            )
    );
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => return fail(&err.into(), json),
    };
    match runtime.block_on(dispatch(invocation)) {
        Ok(Outcome::Code(code)) => code,
        Ok(Outcome::Done(done)) => {
            if json {
                println!("{}", done.json);
            } else if !done.text.is_empty() {
                println!("{}", printable(&done.text));
            }
            done.code
        }
        Err(err) => fail(&err, json),
    }
}

fn fail(err: &anyhow::Error, json: bool) -> i32 {
    eprintln!("reproit: error: {}", printable(&format!("{err:#}")));
    if json {
        println!("{}", json!({"result": "error", "message": format!("{err:#}")}));
    }
    EXIT_ERROR
}

enum Outcome {
    Code(i32),
    Done(Done),
}

struct KeepFlags {
    name: Option<String>,
    services: Vec<String>,
    answer: AnswerFlags,
    values: Vec<(String, Value)>,
    update: bool,
}

/// `reproit keep` of a capture, or of a trace when `id` is a trace ID.
async fn keep_command(id: String, flags: KeepFlags) -> Result<Done> {
    let KeepFlags { name, services, answer, values, update } = flags;
    match (parse_id(&id), TraceId::try_from(id.clone())) {
        (Err(_), Ok(_)) if update || answer != AnswerFlags::default() || !values.is_empty() => {
            bail!("--answer, --value, and --update are for a capture, not a trace")
        }
        (Err(_), Ok(trace)) => commands::keep_trace(&trace, &services, name.as_deref()).await,
        (id, _) => {
            let mode = if update { KeepMode::Update } else { KeepMode::New };
            let (project, answers) = (Project::open()?, answer.resolve()?);
            let values = values::collect(values)?;
            commands::keep(&project, &id?, name.as_deref(), &answers, &values, mode).await
        }
    }
}

async fn dispatch(invocation: Invocation) -> Result<Outcome> {
    let command = match invocation {
        Invocation::Replay { id, answers, values, diff, debug, .. } => {
            let (mut project, values) = (Project::open()?, values::collect(values)?);
            project.debug(debug);
            let done = commands::replay_id(&project, &id, &answers, &values, diff).await?;
            return Ok(Outcome::Done(done));
        }
        Invocation::File { path, answers, values, diff, debug, argv, .. } => {
            let values = values::collect(values)?;
            let app = (debug, argv);
            let done = export::replay_file(&path, &answers, &values, diff, app).await?;
            return Ok(Outcome::Done(done));
        }
        Invocation::Command(command) => command,
    };
    let done = match command {
        Command::Init { force, cloud, argv } => {
            let dir = std::env::current_dir()?;
            init::run(&dir, force, &argv, cloud.is_some(), &mut std::io::stdout())?;
            if let Some(url) = cloud {
                init::use_cloud(&dir, &url, &mut std::io::stdout())?;
            }
            return Ok(Outcome::Code(0));
        }
        Command::Proxy { argv } => {
            return Ok(Outcome::Code(record::run(&Project::open()?, &argv).await?));
        }
        Command::Mcp => return Ok(Outcome::Code(mcp::serve().await)),
        Command::Bugreport { capture_id, out } => {
            bugreport::run(capture_id.as_deref(), out.as_deref()).await?
        }
        Command::List { kept, all, success, .. } => {
            commands::list(&Project::open()?, Scope::from_flags(kept, all), success).await?
        }
        Command::Export { id, out, keep_columns, keep_values, no_verify, .. } => {
            let keep = export::Keep { columns: keep_columns, values: keep_values };
            let options = export::Options { out, keep, verify: !no_verify };
            export::export(&Project::open()?, &parse_id(&id)?, &options).await?
        }
        Command::Show { id, full, .. } if file::is_path(&id) => {
            export::show_file(std::path::Path::new(&id), full)?
        }
        Command::Show { id, full, .. } => {
            show::show(&Project::open()?, &parse_id(&id)?, full).await?
        }
        Command::Check {
            services,
            report,
            diff,
            markdown,
            values,
            answer,
            from_cloud,
            limit,
            jobs,
            warm,
            shard,
            routes,
            ..
        } => {
            let from_cloud = from_cloud.then(|| usize::from(limit.unwrap_or(50)));
            let jobs = NonZeroUsize::new(usize::from(jobs)).unwrap_or(NonZeroUsize::MIN);
            let opts = check::CheckOpts {
                report,
                diff,
                markdown,
                from_cloud,
                jobs,
                process: check::Process::shared(warm),
                shard,
                routes,
            };
            let (project, values) = (Arc::new(Project::open()?), values::collect(values)?);
            check::check(&project, &services, &values, &answer.resolve()?, opts).await?
        }
        Command::Keep { id, name, services, answer, values, update } => {
            let flags = KeepFlags { name, services, answer, values, update };
            keep_command(id, flags).await?
        }
        Command::Trace { id, services, answer, values, .. } => {
            let trace = TraceId::try_from(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let values = values::collect(values)?;
            let system = system::load(&std::env::current_dir()?, &services, trace.as_str())?;
            commands::trace(&trace, &system, &answer.resolve()?, &values).await?
        }
        Command::Create { spec, name, success, .. } => {
            create::create(&Project::open()?, &create::read_spec(&spec)?, name, success).await?
        }
        Command::Rename { id, name } => match (parse_id(&id), TraceId::try_from(id.clone())) {
            (Err(_), Ok(trace)) => commands::rename_trace(&Project::open()?, &trace, &name)?,
            (id, _) => commands::rename(&Project::open()?, &id?, &name).await?,
        },
        Command::Remove { id, kept_only, .. } => {
            commands::remove(&Project::open()?, &parse_id(&id)?, kept_only).await?
        }
    };
    Ok(Outcome::Done(done))
}
