use crate::workspace::Workspace;
use crate::{
    Violation, access_column_owner, access_purity, adapter_boundaries, admin_fence,
    agent_id_literal, agents_md_budget, agents_symlink, annotations, band_order, base_surface,
    clippy_fence, closed_dependency_list, composition_root, conversation_writer,
    declaration_only_roots, dependency_privacy, deployment_identifiers, duplicate_comment_prose,
    duplicate_constant_value, duplicate_names, env_read_owner, file_size, floor_type_admission,
    manifest_inheritance, migration_contract, module_names, persistence_export,
    persistence_sql_location, port_admission, process_exit, provider_kind_branch, reqwest_default,
    route_coverage, route_registration, row_stays_with_query, sandbox_id_fallback,
    session_line_parsing, single_implementation_trait, sqlx_test_migrations, status_literal_owner,
    store_privacy, table_ownership, token_owner, transport_direction, vendor_crate_owner,
    vendor_type_export, wildcard_projection, wire_dto_construction, workspace_id_prefix,
};
use anyhow::{Context, Result};

/// One rule: its name, what it asserts, and the check that finds its breaches.
pub struct Rule {
    pub name: &'static str,
    pub about: &'static str,
    pub check: fn(&Workspace) -> Result<Vec<Violation>>,
}

/// Register each rule from its own module, so a rule's name cannot be paired
/// with another rule's check.
macro_rules! rules {
    ($($module:ident => $about:literal),+ $(,)?) => {
        /// Every rule, in the order the report prints them.
        ///
        /// The single registration point; [`run_all`] iterates it, so a rule
        /// cannot be named here and left out of the run.
        pub const RULES: &[Rule] = &[$(Rule {
            name: $module::RULE,
            about: $about,
            check: $module::check,
        }),+];
    };
}

rules!(
    declaration_only_roots => "Library and namespace roots contain declarations and re-exports.",
    route_registration => "Routes register handlers and middleware without operation bodies.",
    transport_direction => "Domain operations do not depend on HTTP adapters.",
    persistence_sql_location => "SQL execution stays with persistence owners.",
    persistence_export => "Domain persistence stays inside the crate that owns its tables.",
    process_exit => "Process termination stays in executable entry functions.",
    env_read_owner => "Environment reads stay in a binary's Config, and each name in one crate.",
    reqwest_default => "A reqwest client is not built through `Default`, which sets no timeout.",
    wire_dto_construction => "Only the wire edge builds an api-schemas `*Request`.",
    adapter_boundaries => "Bindings and providers keep their Adapter module boundaries.",
    store_privacy => "Store types and drivers stay with table owners.",
    table_ownership => "Production SQL names only tables its crate owns.",
    conversation_writer => "Only the Projector writes the conversation read model.",
    session_line_parsing => "Only a SessionFormat reads a harness session line.",
    composition_root => "State and concrete stores are assembled at the composition root.",
    single_implementation_trait => "A public trait has multiple implementations or an exercised mock.",
    port_admission => "Ports contain contracts with independent consumers.",
    floor_type_admission => "Shared values have independent consumers.",
    agents_symlink => "Repository instructions have compatibility symlinks.",
    row_stays_with_query => "SQL decoding stays with a driver-owning crate.",
    base_surface => "Adapter transport dependencies are feature gated.",
    closed_dependency_list => "Shared values declare only value-level dependencies.",
    annotations => "Exceptions name a registered, applicable rule and carry a reason.",
    clippy_fence => "A clippy fence path into this workspace names an item that exists.",
    band_order => "Workspace dependencies point strictly down the band order.",
    manifest_inheritance => "Members inherit package identity and lints.",
    duplicate_names => "A public type name is defined in more than one shared-vocabulary crate.",
    dependency_privacy => "A crate names a dependency its band forbids.",
    module_names => "A module is named for the kind of thing it holds rather than for its domain.",
    file_size => "A source file stays under the line limit.",
    agents_md_budget => "An AGENTS.md stays within its line budget.",
    duplicate_comment_prose => "Comment prose is not copied between files.",
    vendor_crate_owner => "A vendor SDK is declared only by the crate that adapts it.",
    vendor_type_export => "No public API names a vendor SDK type; its owner translates it.",
    duplicate_constant_value => "A literal constant value is defined in more than one production crate.",
    sqlx_test_migrations => "Database tests reach the shared migrations through each crate's symlink.",
    agent_id_literal => "Production code names an agent profile through `AgentProfile`, not its wire id.",
    deployment_identifiers => "No tracked file names a private deployment's hosts or ids.",
    migration_contract => "A migration dropping or renaming a table or column names the release that stopped reading it.",
    provider_kind_branch => "Only the source-control drivers and `server::compose` branch on the provider kind.",
    wildcard_projection => "Production SQL names its projected columns rather than `*`.",
    status_literal_owner => "Production SQL takes an enum-backed column's value from its `string_enum!`, not a quoted literal.",
    access_purity => "The access crate depends on nothing outside its closed list.",
    workspace_id_prefix => "Only `WorkspaceId` builds or tests for the `ws_` id prefix.",
    access_column_owner => "Only task creation and its backfill write a Task's stored access.",
    admin_fence => "Only the identity crate builds an admin `ScopeContext`.",
    token_owner => "Only `SandboxCallers` verifies a sandbox's task token.",
    route_coverage => "Every route and gRPC call a sandbox reaches has a route-table entry.",
    sandbox_id_fallback => "A Task's Sandbox is read through `Task::sandbox_id()`, not a hand-written fallback.",
);

/// Run every registered rule against one workspace read.
///
/// `ws` caches its parsed source index, so the whole set costs one parse.
pub fn run_all(ws: &Workspace) -> Result<Vec<Violation>> {
    let mut found = Vec::new();
    for rule in RULES {
        // Name the rule: every test reads this one run, so a bare error would
        // panic all of them with the same message.
        found.extend((rule.check)(ws).with_context(|| format!("rule `{}`", rule.name))?);
    }
    found.sort();
    Ok(found)
}
