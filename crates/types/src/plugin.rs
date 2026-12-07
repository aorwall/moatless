//! Plugin activation records as the deployment's Helm values declare them.

use std::collections::BTreeMap;

/// One declared activation record's flags.
///
/// Unknown fields fail the load rather than read a misspelt `always` as false.
///
/// arch-allow(floor-type-admission): `DeclaredUser` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredActivationFlags {
    pub enabled: bool,
    #[serde(default)]
    pub always: bool,
    #[serde(default)]
    pub frontload: bool,
}

/// One person's records for one plugin, as an `auth.users` entry's `plugins`
/// declares them.
///
/// arch-allow(floor-type-admission): `DeclaredUser` names it, so it sits in
/// the same crate.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredPluginRecords {
    /// The whole-plugin record; none when unsaid.
    #[serde(default)]
    pub activation: Option<DeclaredActivationFlags>,
    /// One record per named skill.
    #[serde(default)]
    pub skills: BTreeMap<String, DeclaredActivationFlags>,
}
