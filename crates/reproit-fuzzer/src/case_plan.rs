use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use reproit_core::identity::Digest;

use crate::{Error, ErrorCode, campaign::CampaignFile};

#[derive(Debug, Default, Clone)]
pub struct CaseStore {
    paths: BTreeMap<PathBuf, Digest>,
    payloads: BTreeMap<Digest, Vec<u8>>,
    total_bytes: u64,
}

impl CaseStore {
    pub fn load(workspace: &Path, campaign: &CampaignFile) -> Result<Self, Error> {
        let mut store = Self::default();
        for workload in &campaign.workload {
            let path = match workload {
                crate::campaign::Workload::Http { body_template, .. } => body_template.as_ref(),
                crate::campaign::Workload::Queue {
                    payload_template, ..
                } => payload_template.as_ref(),
            };
            if let Some(path) = path {
                let resolved = workspace.join(path);
                let canonical_workspace = workspace.canonicalize()?;
                let canonical_path = resolved.canonicalize()?;
                if !canonical_path.starts_with(&canonical_workspace) {
                    return Err(Error::new(
                        ErrorCode::Bounds,
                        "The payload path leaves the campaign workspace.",
                    ));
                }
                let bytes = fs::read(canonical_path)?;
                let digest = store.insert(bytes, campaign.limits.max_payload_bytes)?;
                store.paths.insert(path.clone(), digest);
            }
        }
        store.insert(Vec::new(), campaign.limits.max_payload_bytes)?;
        if store.total_bytes > campaign.limits.max_total_bytes {
            return Err(Error::new(
                ErrorCode::Bounds,
                "The seed payloads exceed the campaign byte limit.",
            ));
        }
        Ok(store)
    }

    pub fn insert(&mut self, bytes: Vec<u8>, max_payload_bytes: u64) -> Result<Digest, Error> {
        let size = u64::try_from(bytes.len()).map_err(|_| {
            Error::new(ErrorCode::Bounds, "The payload size cannot be represented.")
        })?;
        if size > max_payload_bytes {
            return Err(Error::new(
                ErrorCode::Bounds,
                "A payload exceeds the campaign payload limit.",
            ));
        }
        let digest = Digest::of(&bytes);
        if !self.payloads.contains_key(&digest) {
            self.total_bytes = self.total_bytes.checked_add(size).ok_or_else(|| {
                Error::new(ErrorCode::Bounds, "The payload byte count overflowed.")
            })?;
            self.payloads.insert(digest, bytes);
        }
        Ok(digest)
    }

    pub fn get(&self, digest: Digest) -> Option<&[u8]> {
        self.payloads.get(&digest).map(Vec::as_slice)
    }

    pub fn replace_from(&mut self, source: &Self) {
        self.paths.clone_from(&source.paths);
        self.payloads.clone_from(&source.payloads);
        self.total_bytes = source.total_bytes;
    }

    pub fn digest_for_path(&self, path: &Path) -> Option<Digest> {
        self.paths.get(path).copied()
    }

    pub const fn total_bytes(&self) -> u64 {
        self.total_bytes
    }
}
