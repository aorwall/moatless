//! Architecture rules for the Moatless workspace.
//!
//! A rule reads the workspace and returns [`Violation`]s. `arch-report` prints
//! them and exits 0; `tests/architecture.rs` fails on ones absent from
//! `arch-baseline.json`, or on any of them under `ARCH_STRICT=1`.

pub mod access_column_owner;
pub mod access_purity;
pub mod adapter_boundaries;
pub mod admin_fence;
pub mod agent_id_literal;
pub mod agents_md_budget;
pub mod agents_symlink;
pub mod annotations;
pub mod band_order;
pub mod base_surface;
pub mod baseline;
pub mod clippy_fence;
pub mod closed_dependency_list;
pub mod comment_block_size;
pub mod composition_root;
pub mod conversation_writer;
pub mod declaration_only_roots;
pub mod dependency_privacy;
pub mod deployment_identifiers;
pub mod duplicate_comment_prose;
pub mod duplicate_constant_value;
pub mod duplicate_names;
pub mod env_read_owner;
pub mod file_size;
pub mod floor_type_admission;
pub mod manifest_inheritance;
pub mod migration_contract;
pub mod module_names;
pub mod persistence_export;
pub mod persistence_sql_location;
pub mod port_admission;
pub mod process_exit;
pub mod provider_kind_branch;
mod public_api;
pub mod reqwest_default;
pub mod route_coverage;
pub mod route_registration;
pub mod row_stays_with_query;
pub mod sandbox_id_fallback;
pub mod session_line_parsing;
pub mod single_implementation_trait;
mod source_index;
mod sql;
pub mod sqlx_test_migrations;
pub mod status_literal_owner;
pub mod store_privacy;
pub mod table_ownership;
pub mod token_owner;
pub mod transport_direction;
pub mod vendor_crate_owner;
pub mod vendor_type_export;
pub mod wildcard_projection;
pub mod wire_dto_construction;
pub mod workspace;
pub mod workspace_id_prefix;

mod runner;
mod violation;
pub use runner::{RULES, Rule, run_all};
pub use violation::Violation;

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture I/O must succeed")]
pub(crate) mod fixtures;

#[cfg(test)]
#[allow(clippy::expect_used, reason = "fixture rules must run")]
mod regressions;

#[cfg(test)]
#[allow(clippy::expect_used, reason = "source fixtures must parse")]
mod source_roles_tests;
