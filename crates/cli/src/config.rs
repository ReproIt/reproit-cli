//! The project: the directory that holds `reproit.toml`, its config, and the
//! places where captures and kept checks live.

use std::path::PathBuf;

use reproit_engine::sink::Store;
use reproit_record::config::{Config, FILE_NAME};

use crate::error::CliError;

pub struct Project {
    pub root: PathBuf,
    pub config: Config,
}

impl Project {
    pub fn find() -> Result<Project, CliError> {
        let start = std::env::current_dir().map_err(|e| CliError::io("current directory", &e))?;
        let Some(root) = start.ancestors().find(|dir| dir.join(FILE_NAME).is_file()) else {
            let place = start.display();
            let reason = format!("no {FILE_NAME} in {place} or a parent: run `reproit init`");
            return Err(CliError::Usage(reason));
        };
        let config =
            Config::load(&root.join(FILE_NAME)).map_err(|e| CliError::Config(e.to_string()))?;
        Ok(Project {
            root: root.to_path_buf(),
            config,
        })
    }

    /// Kept checks are committed to git.
    pub fn kept_dir(&self) -> PathBuf {
        self.root.join("reproit").join("kept")
    }

    pub fn kept_path(&self, id: &str) -> PathBuf {
        self.kept_dir().join(format!("{id}.json"))
    }

    pub fn start_argv(&self) -> Result<Vec<String>, CliError> {
        self.config
            .app
            .start_argv()
            .map_err(|e| CliError::Config(e.to_string()))
    }

    /// The configured sink, or `.reproit/` when there is none.
    pub fn store(&self) -> Result<Store, CliError> {
        Ok(Store::open(self.config.sink.as_ref(), &self.root)?)
    }
}
