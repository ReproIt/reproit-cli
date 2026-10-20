// Generated contract copies are checked against the canonical specs by packaged_contracts.
pub const CORE_SCHEMAS: &str = include_str!("../contracts/schemas.json");
pub const CLOUD_API_SCHEMAS: &str = include_str!("../contracts/cloud-api-schemas.json");
pub const MCP_SCHEMAS: &str = include_str!("../contracts/mcp-schemas.json");
pub const PROTOCOL_VECTORS: &str = include_str!("../contracts/protocol-vectors.json");
// Consumers outside this workspace, such as Cloud, read the shared test vectors from here.
pub const CORE_VECTORS: &str = include_str!("../contracts/vectors.json");
pub const CLOUD_API_VECTORS: &str = include_str!("../contracts/cloud-api-vectors.json");
pub const DEFERRED_CANDIDATE_VECTOR: &str =
    include_str!("../contracts/deferred-candidate-vector.json");
