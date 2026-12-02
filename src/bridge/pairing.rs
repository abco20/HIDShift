use crate::ids::HostId;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PairingSession {
    pub host_id: HostId,
    pub deadline_ms: u64,
}
