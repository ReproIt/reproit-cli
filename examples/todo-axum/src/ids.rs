use uuid::Uuid;

/// Session IDs and attachment object keys both come from here.
pub fn new_uuid() -> Uuid {
    Uuid::new_v4()
}
