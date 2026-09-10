use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use reproit_sdk_platform::process::{CLEANUP_TIMEOUT, ProcessTree, finish_reader};
use serde::{Deserialize, Serialize};

use crate::{Error, ErrorCode, campaign::CampaignFile, limits::ExecutionLimits};

const AFL_BINARY: &str = "afl-fuzz";
const MAX_ARGUMENTS: usize = 128;
const MAX_ARGUMENT_BYTES: usize = 4_096;
const MAX_DICTIONARIES: usize = 64;
const MAX_DICTIONARY_BYTES: u64 = 1_048_576;
const MAX_DICTIONARY_TOKENS: usize = 4_096;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SearchEngine {
    #[default]
    BuiltIn,
    AflPlusPlus,
    LibFuzzer,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchConfig {
    #[serde(default)]
    pub engine: SearchEngine,
    #[serde(default)]
    pub program: Option<PathBuf>,
    #[serde(default)]
    pub arguments: Vec<String>,
    #[serde(default = "default_corpus_path")]
    pub corpus: PathBuf,
    #[serde(default)]
    pub dictionary: Vec<PathBuf>,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            engine: SearchEngine::BuiltIn,
            program: None,
            arguments: Vec::new(),
            corpus: default_corpus_path(),
            dictionary: Vec::new(),
        }
    }
}

impl SearchConfig {
    pub fn validate(&self) -> Result<(), Error> {
        if self.arguments.len() > MAX_ARGUMENTS
            || self.arguments.iter().any(|argument| {
                argument.is_empty()
                    || argument.len() > MAX_ARGUMENT_BYTES
                    || argument.contains(['\0', '\n', '\r'])
            })
            || !is_relative_path(&self.corpus)
            || self.dictionary.len() > MAX_DICTIONARIES
            || self.dictionary.iter().any(|path| !is_relative_path(path))
        {
            return Err(Error::campaign("The search configuration is invalid."));
        }
        match self.engine {
            SearchEngine::BuiltIn if self.program.is_none() => Ok(()),
            SearchEngine::BuiltIn => Err(Error::campaign(
                "The built-in search engine cannot specify a target program.",
            )),
            SearchEngine::AflPlusPlus | SearchEngine::LibFuzzer
                if self
                    .program
                    .as_ref()
                    .is_some_and(|program| is_relative_path(program)) =>
            {
                Ok(())
            }
            SearchEngine::AflPlusPlus | SearchEngine::LibFuzzer => Err(Error::campaign(
                "An external search engine requires a relative target program.",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum FindingKind {
    Crash,
    Hang,
    Artifact,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SearchFinding {
    pub kind: FindingKind,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SearchRun {
    pub engine: SearchEngine,
    pub findings: Vec<SearchFinding>,
    pub status: ExitStatus,
    pub stats: SearchStats,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct SearchStats {
    pub elapsed_millis: u64,
    pub executions: Option<u64>,
    pub execution_rate_milli: Option<u64>,
    pub coverage_edges: Option<u64>,
    pub corpus_entries: Option<u64>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct Invocation {
    program: String,
    arguments: Vec<String>,
}

pub fn run(
    workspace: &Path,
    campaign: &CampaignFile,
    limits: &ExecutionLimits,
    production_authorization: Option<&str>,
) -> Result<Option<SearchRun>, Error> {
    campaign.validate()?;
    limits.validate()?;
    campaign.require_production_authorization(
        production_authorization.is_some_and(|value| !value.is_empty() && value.len() <= 16_384),
    )?;
    let engine = campaign.search.engine;
    if engine == SearchEngine::BuiltIn {
        return Ok(None);
    }
    let program = campaign
        .search
        .program
        .as_ref()
        .ok_or_else(|| Error::campaign("The external search target is missing."))?;
    let target = resolve_workspace_path(workspace, program, false)?;
    let corpus = resolve_workspace_path(workspace, &campaign.search.corpus, true)?;
    let output = prepare_output(workspace)?;
    let dictionary = prepare_dictionary(
        workspace,
        &campaign.search.dictionary,
        &output,
        limits.campaign.max_payload_bytes,
    )?;
    let invocation = build_invocation(
        engine,
        &target,
        &campaign.search.arguments,
        &corpus,
        &output,
        dictionary.as_deref(),
        limits,
    )?;
    let started = Instant::now();
    let status = execute_search(&invocation, &output, limits)?;
    let findings = find_results(&output, engine, limits.campaign.max_cases)?;
    let search_stats = read_stats(&output, engine, started.elapsed(), limits.max_output_bytes)?;
    Ok(Some(SearchRun {
        engine,
        findings,
        status,
        stats: search_stats,
    }))
}

fn total_search_duration(limits: &ExecutionLimits) -> Result<Duration, Error> {
    let seconds = limits
        .campaign
        .max_case_seconds
        .checked_mul(limits.campaign.max_cases)
        .ok_or_else(|| Error::new(ErrorCode::Bounds, "The search duration overflowed."))?;
    Ok(Duration::from_secs(seconds))
}

fn execute_search(
    invocation: &Invocation,
    output: &Path,
    limits: &ExecutionLimits,
) -> Result<ExitStatus, Error> {
    let log = fs::File::create(output.join("engine.log"))?;
    let error_log = log.try_clone()?;
    let mut command = Command::new(&invocation.program);
    command
        .args(&invocation.arguments)
        .env("REPROIT_FUZZ_TARGET", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ProcessTree::spawn(command)?;
    let stdout = child
        .take_stdout()
        .ok_or_else(|| Error::adapter("Search output is unavailable."))?;
    let stderr = child
        .take_stderr()
        .ok_or_else(|| Error::adapter("Search errors are unavailable."))?;
    let bytes = Arc::new(AtomicU64::new(0));
    let stdout = capture_log(stdout, log, Arc::clone(&bytes), limits.max_output_bytes);
    let stderr = capture_log(
        stderr,
        error_log,
        Arc::clone(&bytes),
        limits.max_output_bytes,
    );
    let status = wait_for_completion(
        &mut child,
        total_search_duration(limits)?,
        &bytes,
        limits.max_output_bytes,
    );
    let cleanup = child.terminate();
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    let stdout = finish_reader(stdout, deadline);
    let stderr = finish_reader(stderr, deadline);
    cleanup?;
    stdout??;
    stderr??;
    if bytes.load(Ordering::Acquire) > limits.max_output_bytes {
        return Err(Error::new(
            ErrorCode::Bounds,
            "The search output exceeds its byte limit.",
        ));
    }
    status
}

fn capture_log(
    mut stream: impl Read + Send + 'static,
    mut log: fs::File,
    bytes: Arc<AtomicU64>,
    maximum: u64,
) -> thread::JoinHandle<std::io::Result<()>> {
    thread::spawn(move || {
        let result = (|| {
            let mut buffer = [0; 8_192];
            loop {
                let count = stream.read(&mut buffer)?;
                if count == 0 {
                    return Ok(());
                }
                let previous = bytes.fetch_add(count as u64, Ordering::AcqRel);
                let accepted = count
                    .min(usize::try_from(maximum.saturating_sub(previous)).unwrap_or(usize::MAX));
                log.write_all(&buffer[..accepted])?;
                if accepted != count {
                    return Ok(());
                }
            }
        })();
        if result.is_err() {
            bytes.store(u64::MAX / 2, Ordering::Release);
        }
        result
    })
}

fn wait_for_completion(
    child: &mut ProcessTree,
    timeout: Duration,
    bytes: &AtomicU64,
    maximum: u64,
) -> Result<ExitStatus, Error> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| Error::new(ErrorCode::Bounds, "The search deadline overflowed."))?;
    loop {
        if bytes.load(Ordering::Acquire) > maximum {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The search output exceeds its byte limit.",
            ));
        }
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(Error::new(
                ErrorCode::Timeout,
                "The search engine reached its time limit.",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn prepare_output(workspace: &Path) -> Result<PathBuf, Error> {
    let workspace = workspace.canonicalize()?;
    let parent = workspace.join(".reproit");
    match fs::create_dir(&parent) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    if !fs::symlink_metadata(&parent)?.file_type().is_dir() || parent.canonicalize()? != parent {
        return Err(Error::campaign(
            "The search output parent must be a regular directory.",
        ));
    }
    let output = parent.join("search-output");
    clear_output(&output)?;
    fs::create_dir(&output)?;
    fs::create_dir(output.join("artifacts"))?;
    Ok(output)
}

fn build_invocation(
    engine: SearchEngine,
    target: &Path,
    arguments: &[String],
    corpus: &Path,
    output: &Path,
    dictionary: Option<&Path>,
    limits: &ExecutionLimits,
) -> Result<Invocation, Error> {
    let target = target
        .to_str()
        .ok_or_else(|| Error::campaign("The search target path is not valid UTF-8."))?;
    let corpus = corpus
        .to_str()
        .ok_or_else(|| Error::campaign("The search corpus path is not valid UTF-8."))?;
    let output = output
        .to_str()
        .ok_or_else(|| Error::campaign("The search output path is not valid UTF-8."))?;
    let dictionary = match dictionary {
        Some(path) => Some(
            path.to_str()
                .ok_or_else(|| Error::campaign("The search dictionary path is not valid UTF-8."))?,
        ),
        None => None,
    };
    let mut command_arguments = Vec::new();
    match engine {
        SearchEngine::AflPlusPlus => {
            command_arguments.extend([
                "-i".to_owned(),
                corpus.to_owned(),
                "-o".to_owned(),
                output.to_owned(),
                "-V".to_owned(),
                total_search_duration(limits)?.as_secs().to_string(),
                "--".to_owned(),
                target.to_owned(),
            ]);
            if let Some(dictionary) = dictionary {
                command_arguments.splice(0..0, ["-x".to_owned(), dictionary.to_owned()]);
            }
            command_arguments.extend(arguments.iter().cloned());
            command_arguments.push("@@".to_owned());
            Ok(Invocation {
                program: AFL_BINARY.to_owned(),
                arguments: command_arguments,
            })
        }
        SearchEngine::LibFuzzer => {
            command_arguments.extend(arguments.iter().cloned());
            command_arguments.extend([
                format!(
                    "-max_total_time={}",
                    total_search_duration(limits)?.as_secs()
                ),
                format!("-runs={}", limits.campaign.max_cases),
                format!("-artifact_prefix={output}/artifacts/"),
                corpus.to_owned(),
            ]);
            if let Some(dictionary) = dictionary {
                command_arguments.insert(0, format!("-dict={dictionary}"));
            }
            Ok(Invocation {
                program: target.to_owned(),
                arguments: command_arguments,
            })
        }
        SearchEngine::BuiltIn => Err(Error::campaign(
            "The built-in engine has no external invocation.",
        )),
    }
}

fn find_results(
    output: &Path,
    engine: SearchEngine,
    maximum: u64,
) -> Result<Vec<SearchFinding>, Error> {
    let roots = match engine {
        SearchEngine::AflPlusPlus => [
            (output.join("default/crashes"), FindingKind::Crash),
            (output.join("default/hangs"), FindingKind::Hang),
        ]
        .into_iter()
        .collect::<Vec<_>>(),
        SearchEngine::LibFuzzer => vec![(output.join("artifacts"), FindingKind::Artifact)],
        SearchEngine::BuiltIn => Vec::new(),
    };
    let mut findings = Vec::new();
    let maximum = maximum.min(65_536);
    let mut visited = 0_u64;
    for (root, kind) in roots {
        match fs::symlink_metadata(&root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            result => {
                if !result?.file_type().is_dir()
                    || !root.canonicalize()?.starts_with(output.canonicalize()?)
                {
                    return Err(Error::adapter(
                        "Search findings are outside the output directory.",
                    ));
                }
            }
        }
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            visited += 1;
            if visited > maximum.saturating_add(2) {
                return Err(Error::new(
                    ErrorCode::Bounds,
                    "The search has too many directory entries.",
                ));
            }
            let path = entry.path();
            if entry.file_name() == "README.txt" {
                continue;
            }
            if entry.file_type()?.is_file() {
                if findings.len() as u64 >= maximum {
                    return Err(Error::new(
                        ErrorCode::Bounds,
                        "The search has too many findings.",
                    ));
                }
                findings.push(SearchFinding { kind, path });
            }
        }
    }
    findings.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(findings)
}

fn clear_output(output: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(output) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(Error::campaign(
            "The search output directory cannot be a symbolic link.",
        )),
        Ok(metadata) if metadata.is_dir() => {
            fs::remove_dir_all(output)?;
            Ok(())
        }
        Ok(_) => {
            fs::remove_file(output)?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn prepare_dictionary(
    workspace: &Path,
    paths: &[PathBuf],
    output: &Path,
    maximum_token_bytes: u64,
) -> Result<Option<PathBuf>, Error> {
    if paths.is_empty() {
        return Ok(None);
    }
    let dictionary_path = output.join("dictionary.txt");
    let mut file = fs::File::create(&dictionary_path)?;
    let mut token_count = 0_usize;
    let mut total_bytes = 0_u64;
    for relative in paths {
        let path = resolve_workspace_path(workspace, relative, false)?;
        let size = fs::metadata(&path)?.len();
        if size > MAX_DICTIONARY_BYTES
            || total_bytes
                .checked_add(size)
                .is_none_or(|total| total > MAX_DICTIONARY_BYTES)
        {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The search dictionary exceeds its byte limit.",
            ));
        }
        let bytes = fs::read(path)?;
        for token in bytes
            .split(|byte| *byte == b'\n' || *byte == b'\r')
            .filter(|token| !token.is_empty())
        {
            if token.len() as u64 > maximum_token_bytes {
                return Err(Error::new(
                    ErrorCode::Bounds,
                    "A search dictionary token exceeds the payload limit.",
                ));
            }
            token_count = token_count.checked_add(1).ok_or_else(|| {
                Error::new(ErrorCode::Bounds, "The dictionary token count overflowed.")
            })?;
            if token_count > MAX_DICTIONARY_TOKENS {
                return Err(Error::new(
                    ErrorCode::Bounds,
                    "The search dictionary has too many tokens.",
                ));
            }
            total_bytes = total_bytes
                .checked_add(token.len() as u64)
                .ok_or_else(|| Error::new(ErrorCode::Bounds, "The dictionary size overflowed."))?;
            if total_bytes > MAX_DICTIONARY_BYTES {
                return Err(Error::new(
                    ErrorCode::Bounds,
                    "The search dictionary exceeds its byte limit.",
                ));
            }
            write!(file, "token_{token_count}=\"")?;
            for byte in token {
                match byte {
                    b'\\' => file.write_all(b"\\\\")?,
                    b'"' => file.write_all(b"\\\"")?,
                    0x20..=0x7e => file.write_all(&[*byte])?,
                    byte => write!(file, "\\x{byte:02x}")?,
                }
            }
            file.write_all(b"\"\n")?;
        }
    }
    if token_count == 0 {
        return Ok(None);
    }
    Ok(Some(dictionary_path))
}

fn read_stats(
    output: &Path,
    engine: SearchEngine,
    elapsed: Duration,
    maximum_bytes: u64,
) -> Result<SearchStats, Error> {
    let mut stats = SearchStats {
        elapsed_millis: elapsed.as_millis().try_into().unwrap_or(u64::MAX),
        executions: None,
        execution_rate_milli: None,
        coverage_edges: None,
        corpus_entries: None,
    };
    let path = match engine {
        SearchEngine::AflPlusPlus => output.join("default/fuzzer_stats"),
        SearchEngine::LibFuzzer => output.join("engine.log"),
        SearchEngine::BuiltIn => return Ok(stats),
    };
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(stats),
        result => {
            if !result?.file_type().is_file()
                || !path.canonicalize()?.starts_with(output.canonicalize()?)
            {
                return Err(Error::adapter(
                    "Search statistics are outside the output directory.",
                ));
            }
        }
    }
    let contents = match fs::File::open(path) {
        Ok(file) => {
            if !file.metadata()?.is_file() {
                return Err(Error::adapter("Search statistics are not a regular file."));
            }
            let mut contents = String::new();
            file.take(maximum_bytes.saturating_add(1))
                .read_to_string(&mut contents)?;
            if contents.len() as u64 > maximum_bytes {
                return Err(Error::new(
                    ErrorCode::Bounds,
                    "The search statistics exceed their byte limit.",
                ));
            }
            contents
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(stats),
        Err(error) => return Err(error.into()),
    };
    let mut values = std::collections::BTreeMap::new();
    for line in contents.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        values.insert(key.trim(), value.trim());
    }
    stats.executions = values
        .get("execs_done")
        .or_else(|| values.get("stat::number_of_executed_units"))
        .and_then(|value| value.parse().ok());
    stats.coverage_edges = values
        .get("edges_found")
        .and_then(|value| value.parse().ok());
    stats.corpus_entries = values
        .get("paths_total")
        .or_else(|| values.get("stat::new_units_added"))
        .and_then(|value| value.parse().ok());
    stats.execution_rate_milli = values
        .get("execs_per_sec")
        .or_else(|| values.get("stat::average_exec_per_sec"))
        .and_then(|value| parse_rate_milli(value));
    Ok(stats)
}

fn parse_rate_milli(value: &str) -> Option<u64> {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    let whole = whole.parse::<u64>().ok()?;
    let mut fractional_milli =
        fraction
            .as_bytes()
            .iter()
            .take(3)
            .try_fold(0_u64, |total, byte| {
                total
                    .checked_mul(10)?
                    .checked_add(u64::from(byte.checked_sub(b'0')?))
            })?;
    for _ in fraction.len().min(3)..3 {
        fractional_milli = fractional_milli.checked_mul(10)?;
    }
    whole.checked_mul(1_000)?.checked_add(fractional_milli)
}

fn resolve_workspace_path(
    workspace: &Path,
    relative: &Path,
    require_directory: bool,
) -> Result<PathBuf, Error> {
    if !is_relative_path(relative) {
        return Err(Error::campaign("A search path must be relative."));
    }
    let workspace = workspace.canonicalize()?;
    let path = workspace.join(relative).canonicalize()?;
    if !path.starts_with(&workspace)
        || (require_directory && !path.is_dir())
        || (!require_directory && !path.is_file())
    {
        return Err(Error::campaign("A search path is outside the workspace."));
    }
    Ok(path)
}

fn is_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.is_relative()
        && path
            .components()
            .all(|component| !matches!(component, std::path::Component::ParentDir))
}

fn default_corpus_path() -> PathBuf {
    PathBuf::from("corpus")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use reproit_core::model::FuzzCampaignLimits;

    use super::{SearchConfig, SearchEngine, build_invocation};
    use crate::limits::ExecutionLimits;

    fn limits() -> ExecutionLimits {
        ExecutionLimits {
            campaign: FuzzCampaignLimits {
                max_actions_per_case: 4,
                max_actions_per_second: 10,
                max_case_seconds: 9,
                max_cases: 12,
                max_concurrency: 1,
                max_payload_bytes: 1024,
                max_total_bytes: 4096,
            },
            max_fault_duration_ms: 100,
            max_output_bytes: 4096,
            max_processes: 2,
            max_restarts: 2,
        }
    }

    #[test]
    fn afl_invocation_uses_the_target_input_placeholder() {
        let invocation = build_invocation(
            SearchEngine::AflPlusPlus,
            Path::new("target"),
            &["--mode".to_owned()],
            Path::new("corpus"),
            Path::new("output"),
            None,
            &limits(),
        )
        .expect("invocation");
        assert_eq!(invocation.program, "afl-fuzz");
        assert_eq!(invocation.arguments.last(), Some(&"@@".to_owned()));
        assert!(invocation.arguments.contains(&"-V".to_owned()));
    }

    #[test]
    fn libfuzzer_invocation_uses_campaign_limits() {
        let invocation = build_invocation(
            SearchEngine::LibFuzzer,
            Path::new("target"),
            &[],
            Path::new("corpus"),
            Path::new("output"),
            None,
            &limits(),
        )
        .expect("invocation");
        assert_eq!(invocation.program, "target");
        assert!(
            invocation
                .arguments
                .contains(&"-max_total_time=108".to_owned())
        );
        assert!(invocation.arguments.contains(&"-runs=12".to_owned()));
    }

    #[test]
    fn external_invocation_receives_a_dictionary() {
        let invocation = build_invocation(
            SearchEngine::AflPlusPlus,
            Path::new("target"),
            &[],
            Path::new("corpus"),
            Path::new("output"),
            Some(Path::new("dictionary.txt")),
            &limits(),
        )
        .expect("invocation");
        assert_eq!(invocation.arguments[0], "-x");
        assert_eq!(invocation.arguments[1], "dictionary.txt");
    }

    #[test]
    fn built_in_search_is_the_default() {
        let config = SearchConfig::default();
        assert_eq!(config.engine, SearchEngine::BuiltIn);
        assert_eq!(config.corpus, Path::new("corpus"));
    }

    #[test]
    fn statistics_and_finding_enumeration_are_bounded() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path();
        std::fs::write(output.join("engine.log"), b"1234").unwrap();
        super::read_stats(
            output,
            SearchEngine::LibFuzzer,
            std::time::Duration::ZERO,
            4,
        )
        .unwrap();
        assert!(
            super::read_stats(
                output,
                SearchEngine::LibFuzzer,
                std::time::Duration::ZERO,
                3
            )
            .is_err()
        );
        std::fs::create_dir(output.join("artifacts")).unwrap();
        for name in ["first", "second"] {
            std::fs::write(output.join("artifacts").join(name), b"case").unwrap();
        }
        assert_eq!(
            super::find_results(output, SearchEngine::LibFuzzer, 2)
                .unwrap()
                .len(),
            2
        );
        assert!(super::find_results(output, SearchEngine::LibFuzzer, 1).is_err());
    }
}
