mod support;

use std::{fs, path::Path};

use reproit_core::model::FuzzAction;
use reproit_fuzzer::{
    campaign::CampaignFile,
    case_plan::CaseStore,
    seed::{FuzzEngine, SeededMutationalEngine},
};

#[test]
fn one_seed_and_version_produce_the_same_case_plans() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::create_dir(workspace.path().join("seed")).expect("seed");
    let campaign =
        CampaignFile::parse(&support::campaign_text("bin/service", 18_080)).expect("campaign");
    let prepared = campaign
        .prepare(
            workspace.path(),
            support::CAMPAIGN_ID.parse().expect("campaign identifier"),
        )
        .expect("prepared campaign");
    let corpus = CaseStore::load(workspace.path(), &campaign).expect("corpus");
    let mut first =
        SeededMutationalEngine::new(prepared.clone(), corpus.clone(), 17).expect("engine");
    let mut second = SeededMutationalEngine::new(prepared, corpus, 17).expect("engine");

    for _ in 0..10 {
        assert_eq!(
            first.next_case().expect("first case"),
            second.next_case().expect("second case")
        );
    }
    assert!(first.next_case().expect("limit").is_none());
}

#[test]
fn corpus_rejects_payloads_over_the_limit() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::create_dir(workspace.path().join("seed")).expect("seed");
    fs::write(workspace.path().join("payload.bin"), vec![0_u8; 65_537]).expect("payload");
    let text = support::campaign_text("bin/service", 18_080).replace(
        "path = \"/checkout\"",
        "path = \"/checkout\"\nbody_template = \"payload.bin\"",
    );
    let campaign = CampaignFile::parse(&text).expect("campaign");
    assert!(CaseStore::load(workspace.path(), &campaign).is_err());
    assert!(Path::new("payload.bin").is_relative());
}

#[test]
fn queue_workload_produces_a_bounded_delivered_work_action() {
    let workspace = tempfile::tempdir().expect("workspace");
    fs::create_dir(workspace.path().join("seed")).expect("seed");
    let campaign = CampaignFile::parse(&support::queue_campaign_text("bin/service", 18_080))
        .expect("queue campaign");
    let prepared = campaign
        .prepare(
            workspace.path(),
            support::CAMPAIGN_ID.parse().expect("campaign identifier"),
        )
        .expect("prepared campaign");
    let corpus = CaseStore::load(workspace.path(), &campaign).expect("corpus");
    let mut engine = SeededMutationalEngine::new(prepared, corpus, 17).expect("engine");
    let plan = engine.next_case().expect("case plan").expect("one case");
    assert!(plan.actions.iter().any(|action| {
        matches!(
            action,
            FuzzAction::SendQueue { queue, target, .. }
                if queue == "payments" && target == "orders"
        )
    }));
}

#[test]
fn dictionary_entries_join_the_mutation_corpus() {
    let workspace = tempfile::tempdir().expect("campaign workspace");
    fs::create_dir(workspace.path().join("seed")).expect("seed");
    fs::write(workspace.path().join("dictionary.txt"), b"alpha\nbeta\n").expect("dictionary");
    let campaign_text = format!(
        "{}\n[search]\ndictionary = [\"dictionary.txt\"]\n",
        support::campaign_text("bin/service", 18_080)
    );
    let campaign = CampaignFile::parse(&campaign_text).expect("campaign");
    let corpus = CaseStore::load(workspace.path(), &campaign).expect("corpus");
    let mut copied = CaseStore::default();
    copied.replace_from(&corpus);
    assert_eq!(copied.dictionary(), corpus.dictionary());
    assert_eq!(copied.total_bytes(), corpus.total_bytes());
    assert_eq!(corpus.dictionary().len(), 2);
    assert!(corpus.dictionary().iter().all(|digest| {
        corpus
            .get(*digest)
            .is_some_and(|bytes| bytes == b"alpha" || bytes == b"beta")
    }));
}
