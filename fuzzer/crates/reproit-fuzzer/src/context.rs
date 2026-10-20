use reproit_cloud_api::FuzzCampaignGrant;
use reproit_core::{
    canonical,
    crypto::{decode_base64url, encode_base64url, secret_key, sign_bytes},
    identity::{FuzzCaseId, Timestamp},
    model::{FuzzContext, FuzzContextFormat, Validate},
};

use crate::Error;

pub struct FuzzContextIssuer {
    grant: FuzzCampaignGrant,
    signing_key: reproit_core::crypto::SecretKey,
}

impl FuzzContextIssuer {
    pub fn new(grant: FuzzCampaignGrant, now: &Timestamp) -> Result<Self, Error> {
        grant.validate()?;
        if grant.expires_at <= *now {
            return Err(Error::campaign("The campaign grant has expired."));
        }
        let key = decode_base64url::<32>(&grant.grant)
            .map_err(|_| Error::campaign("The campaign grant is invalid."))?;
        Ok(Self {
            grant,
            signing_key: secret_key(key),
        })
    }

    pub fn issue(
        &self,
        case_id: FuzzCaseId,
        expires_at: Timestamp,
        now: &Timestamp,
    ) -> Result<String, Error> {
        if expires_at <= *now || expires_at > self.grant.expires_at {
            return Err(Error::campaign(
                "The fuzz context expiry is outside the campaign grant.",
            ));
        }
        let mut context = FuzzContext {
            campaign_id: self.grant.campaign_id,
            case_id,
            expires_at,
            format: FuzzContextFormat::V1,
            project_id: self.grant.project_id,
            service_id: self.grant.service_id,
            signature: String::new(),
        };
        context.signature = sign_bytes(&canonical::canonical_bytes(&context)?, &self.signing_key);
        context.validate()?;
        Ok(encode_base64url(&canonical::canonical_bytes(&context)?))
    }
}
