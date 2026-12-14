//! What the backend's sandbox-facing proxies share: verifying the pod's task
//! token, reading the Workspace's grant, and forwarding a request upstream
//! without leaking the hop's own headers. `caller` also verifies the task
//! token for REST and sandbox gRPC; it stays here rather than in `sandbox`,
//! a facade that holds no logic.

pub(crate) mod caller;
pub(crate) mod forward;
pub(crate) mod grants;
pub(crate) mod placement;
pub(crate) mod policy_gate;
