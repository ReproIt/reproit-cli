pub mod campaign;
pub(crate) mod command;
pub mod http;
pub mod kubernetes;
pub mod oci;
pub mod process;
pub mod queue;

pub(crate) fn campaign_resource_suffix(
    campaign_id: &reproit_core::identity::FuzzCampaignId,
) -> String {
    let value = campaign_id.as_uuid().simple().to_string();
    value[value.len() - 12..].to_owned()
}
