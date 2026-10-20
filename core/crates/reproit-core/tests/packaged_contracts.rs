use reproit_core::contracts::{
    CLOUD_API_SCHEMAS, CLOUD_API_VECTORS, CORE_SCHEMAS, CORE_VECTORS, DEFERRED_CANDIDATE_VECTOR,
    MCP_SCHEMAS, PROTOCOL_VECTORS,
};

#[test]
fn packaged_contracts_match_the_canonical_specs() {
    for (packaged, canonical) in [
        (CORE_SCHEMAS, include_str!("../../../specs/v1/schemas.json")),
        (
            CLOUD_API_SCHEMAS,
            include_str!("../../../specs/v1/cloud-api-schemas.json"),
        ),
        (
            MCP_SCHEMAS,
            include_str!("../../../specs/v1/mcp-schemas.json"),
        ),
        (
            PROTOCOL_VECTORS,
            include_str!("../../../specs/v1/protocol-vectors.json"),
        ),
        (CORE_VECTORS, include_str!("../../../specs/v1/vectors.json")),
        (
            CLOUD_API_VECTORS,
            include_str!("../../../specs/v1/cloud-api-vectors.json"),
        ),
        (
            DEFERRED_CANDIDATE_VECTOR,
            include_str!("../../../specs/v1/deferred-candidate-vector.json"),
        ),
    ] {
        assert_eq!(packaged.as_bytes(), canonical.as_bytes());
    }
}
