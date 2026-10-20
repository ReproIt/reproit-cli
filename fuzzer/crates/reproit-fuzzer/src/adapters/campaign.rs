use std::{path::Path, time::Duration};

use reproit_core::{
    identity::FuzzCampaignId,
    model::{FuzzAction, FuzzCampaign, FuzzSignal},
};

use crate::{
    Error,
    adapter::{IsolationScope, TargetAdapter},
    adapters::{
        kubernetes::{KubernetesAdapter, KubernetesCase},
        oci::{OciAdapter, OciCase},
        process::{NativeProcessAdapter, ProcessCase},
    },
    campaign::CampaignFile,
    case_plan::CaseStore,
};

pub enum CampaignAdapter {
    Kubernetes(KubernetesAdapter),
    Native(NativeProcessAdapter),
    Oci(OciAdapter),
}

pub enum CampaignCase {
    Kubernetes(KubernetesCase),
    Native(ProcessCase),
    Oci(OciCase),
}

impl CampaignAdapter {
    pub fn new(
        workspace: &Path,
        campaign: CampaignFile,
        corpus: CaseStore,
        campaign_id: FuzzCampaignId,
    ) -> Result<Self, Error> {
        match campaign.adapter.as_str() {
            "kubernetes" => KubernetesAdapter::new(workspace, campaign, corpus, None, campaign_id)
                .map(Self::Kubernetes),
            "native-process" => {
                NativeProcessAdapter::new(workspace, campaign, corpus, None, campaign_id)
                    .map(Self::Native)
            }
            "oci" => OciAdapter::new(workspace, campaign, corpus, None, campaign_id).map(Self::Oci),
            _ => Err(Error::adapter("The campaign adapter is not supported.")),
        }
    }

    pub fn set_context(&mut self, context: Option<String>) {
        match self {
            Self::Kubernetes(adapter) => adapter.set_context(context),
            Self::Native(adapter) => adapter.set_context(context),
            Self::Oci(adapter) => adapter.set_context(context),
        }
    }

    pub fn set_corpus(&mut self, corpus: CaseStore) {
        match self {
            Self::Kubernetes(adapter) => adapter.set_corpus(corpus),
            Self::Native(adapter) => adapter.set_corpus(corpus),
            Self::Oci(adapter) => adapter.set_corpus(corpus),
        }
    }

    pub fn sync_corpus(&mut self, corpus: &CaseStore) -> Result<(), Error> {
        match self {
            Self::Kubernetes(adapter) => adapter.sync_corpus(corpus),
            Self::Native(adapter) => adapter.sync_corpus(corpus),
            Self::Oci(adapter) => adapter.sync_corpus(corpus),
        }
    }
}

impl TargetAdapter for CampaignAdapter {
    type Case = CampaignCase;

    fn isolation_scope(&self) -> IsolationScope {
        match self {
            Self::Kubernetes(adapter) => adapter.isolation_scope(),
            Self::Native(adapter) => adapter.isolation_scope(),
            Self::Oci(adapter) => adapter.isolation_scope(),
        }
    }

    fn validate(&self, campaign: &FuzzCampaign) -> Result<(), Error> {
        match self {
            Self::Kubernetes(adapter) => adapter.validate(campaign),
            Self::Native(adapter) => adapter.validate(campaign),
            Self::Oci(adapter) => adapter.validate(campaign),
        }
    }

    fn payload_bytes(&self, action: &FuzzAction) -> Result<u64, Error> {
        match self {
            Self::Kubernetes(adapter) => adapter.payload_bytes(action),
            Self::Native(adapter) => adapter.payload_bytes(action),
            Self::Oci(adapter) => adapter.payload_bytes(action),
        }
    }

    fn sync_corpus(&mut self, corpus: &CaseStore) -> Result<(), Error> {
        CampaignAdapter::sync_corpus(self, corpus)
    }

    fn set_operation_timeout(&mut self, timeout: Duration) -> Result<(), Error> {
        match self {
            Self::Kubernetes(adapter) => adapter.set_operation_timeout(timeout),
            Self::Native(adapter) => adapter.set_operation_timeout(timeout),
            Self::Oci(adapter) => adapter.set_operation_timeout(timeout),
        }
    }

    fn restore_seed(&mut self, campaign: &FuzzCampaign) -> Result<Self::Case, Error> {
        match self {
            Self::Kubernetes(adapter) => {
                adapter.restore_seed(campaign).map(CampaignCase::Kubernetes)
            }
            Self::Native(adapter) => adapter.restore_seed(campaign).map(CampaignCase::Native),
            Self::Oci(adapter) => adapter.restore_seed(campaign).map(CampaignCase::Oci),
        }
    }

    fn start(&mut self, case: &mut Self::Case) -> Result<(), Error> {
        match (self, case) {
            (Self::Kubernetes(adapter), CampaignCase::Kubernetes(case)) => adapter.start(case),
            (Self::Native(adapter), CampaignCase::Native(case)) => adapter.start(case),
            (Self::Oci(adapter), CampaignCase::Oci(case)) => adapter.start(case),
            _ => Err(case_kind_error()),
        }
    }

    fn apply(&mut self, case: &mut Self::Case, action: &FuzzAction) -> Result<(), Error> {
        match (self, case) {
            (Self::Kubernetes(adapter), CampaignCase::Kubernetes(case)) => {
                adapter.apply(case, action)
            }
            (Self::Native(adapter), CampaignCase::Native(case)) => adapter.apply(case, action),
            (Self::Oci(adapter), CampaignCase::Oci(case)) => adapter.apply(case, action),
            _ => Err(case_kind_error()),
        }
    }

    fn observe(&mut self, case: &mut Self::Case) -> Result<Vec<FuzzSignal>, Error> {
        match (self, case) {
            (Self::Kubernetes(adapter), CampaignCase::Kubernetes(case)) => adapter.observe(case),
            (Self::Native(adapter), CampaignCase::Native(case)) => adapter.observe(case),
            (Self::Oci(adapter), CampaignCase::Oci(case)) => adapter.observe(case),
            _ => Err(case_kind_error()),
        }
    }

    fn cleanup(&mut self, case: Self::Case) -> Result<(), Error> {
        match (self, case) {
            (Self::Kubernetes(adapter), CampaignCase::Kubernetes(case)) => adapter.cleanup(case),
            (Self::Native(adapter), CampaignCase::Native(case)) => adapter.cleanup(case),
            (Self::Oci(adapter), CampaignCase::Oci(case)) => adapter.cleanup(case),
            _ => Err(case_kind_error()),
        }
    }
}

fn case_kind_error() -> Error {
    Error::adapter("The campaign case does not match its adapter.")
}
