use reproit_cloud_api::{FuzzCampaignGrant, FuzzCampaignGrantFormat};
use reproit_core::{
    canonical,
    crypto::{decode_base64url_bytes, secret_key, verification_key},
    identity::Timestamp,
    model::{FuzzContext, verify_fuzz_context},
};
use reproit_fuzzer::context::FuzzContextIssuer;

#[test]
fn campaign_grant_issues_a_scoped_signed_context() {
    let now: Timestamp = "2026-08-29T00:00:00.000Z".parse().unwrap();
    let grant = FuzzCampaignGrant {
        campaign_id: "fc_01890f3e-7b1c-7cc0-8a1b-123456789abc".parse().unwrap(),
        expires_at: "2026-08-30T00:00:00.000Z".parse().unwrap(),
        format: FuzzCampaignGrantFormat::V1,
        grant: reproit_core::crypto::encode_base64url(&[9_u8; 32]),
        project_id: "prj_01890f3e-7b1e-7cc0-8a1b-123456789abc".parse().unwrap(),
        service_id: "svc_01890f3e-7b1f-7cc0-8a1b-123456789abc".parse().unwrap(),
    };
    let issuer = FuzzContextIssuer::new(grant.clone(), &now).unwrap();
    let encoded = issuer
        .issue(
            "case_01890f3e-7b1d-7cc0-8a1b-123456789abc".parse().unwrap(),
            "2026-08-29T00:01:00.000Z".parse().unwrap(),
            &now,
        )
        .unwrap();
    let context: FuzzContext =
        canonical::parse_strict(&decode_base64url_bytes(&encoded).unwrap()).unwrap();
    verify_fuzz_context(
        &context,
        &verification_key(&secret_key([9_u8; 32])),
        grant.project_id,
        grant.service_id,
        &now,
    )
    .unwrap();
}

#[test]
fn context_expiry_cannot_outlive_the_grant() {
    let now: Timestamp = "2026-08-29T00:00:00.000Z".parse().unwrap();
    let grant = FuzzCampaignGrant {
        campaign_id: "fc_01890f3e-7b1c-7cc0-8a1b-123456789abc".parse().unwrap(),
        expires_at: "2026-08-30T00:00:00.000Z".parse().unwrap(),
        format: FuzzCampaignGrantFormat::V1,
        grant: reproit_core::crypto::encode_base64url(&[9_u8; 32]),
        project_id: "prj_01890f3e-7b1e-7cc0-8a1b-123456789abc".parse().unwrap(),
        service_id: "svc_01890f3e-7b1f-7cc0-8a1b-123456789abc".parse().unwrap(),
    };
    let issuer = FuzzContextIssuer::new(grant, &now).unwrap();
    assert!(
        issuer
            .issue(
                "case_01890f3e-7b1d-7cc0-8a1b-123456789abc".parse().unwrap(),
                "2026-08-31T00:00:00.000Z".parse().unwrap(),
                &now,
            )
            .is_err()
    );
}
