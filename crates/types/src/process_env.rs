//! Environment names that decide what a process runs, so no stored secret may
//! carry one into a Task.
//!
//! A denylist, deliberately, rather than an allow rule on the shape of a
//! credential name: an agent stores plain names such as `PLAIN` too. A tool
//! whose variable is missing here is a hole, so add its name when an image
//! gains the tool.

/// Names that make a shell, the loader, git, an interpreter, a build tool or
/// an agent CLI run or load something, or that reroute every connection.
const PROCESS_CONTROL_KEYS: &[&str] = &[
    // Loader and C library.
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "LD_DEBUG_OUTPUT",
    "LD_ORIGIN_PATH",
    "LD_PROFILE",
    "LD_PROFILE_OUTPUT",
    "GCONV_PATH",
    "GLIBC_TUNABLES",
    "LOCPATH",
    // Shell, and the programs other tools start by name.
    "PATH",
    "HOME",
    "SHELL",
    "ENV",
    "IFS",
    "CDPATH",
    "TMPDIR",
    "ZDOTDIR",
    "INPUTRC",
    "SHELLOPTS",
    "PROMPT_COMMAND",
    "PS0",
    "PS1",
    "PS2",
    "PS4",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "MANPAGER",
    "BROWSER",
    "LESSOPEN",
    "LESSCLOSE",
    "SSH_ASKPASS",
    "SUDO_ASKPASS",
    "SSH_SK_PROVIDER",
    // Command-line tools the image ships. Several take options, and so a
    // program, from a variable: `TAR_OPTIONS`, `ZIPOPT`, `LESS`, `MANOPT`.
    "TAR_OPTIONS",
    "ZIPOPT",
    "RIPGREP_CONFIG_PATH",
    "WGETRC",
    "SYSTEM_WGETRC",
    "WGET_ASKPASS",
    "LESS",
    "LESSEDIT",
    "LESSKEY",
    "LESSKEYIN",
    "LESSKEYIN_SYSTEM",
    "LESSKEY_CONTENT",
    "LESSKEY_SYSTEM",
    "MANOPT",
    "MANPATH",
    "DELTA_PAGER",
    "BAT_PAGER",
    "BAT_CONFIG_PATH",
    "VIM",
    "VIMINIT",
    "VIMRUNTIME",
    "GVIMINIT",
    "EXINIT",
    "PSQLRC",
    "PSQL_EDITOR",
    "PSQL_PAGER",
    "PGSYSCONFDIR",
    "KUBECTL_EXTERNAL_DIFF",
    "KUBERC",
    "KUBE_EDITOR",
    "HELM_CONFIG_HOME",
    "HELM_DATA_HOME",
    "HELM_PLUGINS",
    "TERRAFORM_CONFIG",
    "TF_CLI_CONFIG_FILE",
    "TF_DATA_DIR",
    "TF_PLUGIN_CACHE_DIR",
    "RESTIC_PASSWORD_COMMAND",
    // Git and `gh`. `GH_PATH` is the program in `gh`'s credential helper.
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_SSH_VARIANT",
    "GIT_ASKPASS",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_EXTERNAL_DIFF",
    "GIT_EXEC_PATH",
    "GIT_TEMPLATE_DIR",
    "GIT_PROXY_COMMAND",
    "GIT_ALLOW_PROTOCOL",
    "GIT_PROTOCOL_FROM_USER",
    "GIT_ATTR_SOURCE",
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GH_PATH",
    "GH_CONFIG_DIR",
    "GH_EDITOR",
    "GH_PAGER",
    "GH_BROWSER",
    // Interpreters and their package managers.
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_EXTRA_CA_CERTS",
    "NODE_REPL_EXTERNAL_MODULE",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "BUN_OPTIONS",
    "BUN_INSTALL",
    "BUN_INSPECT_PRELOAD",
    "COREPACK_HOME",
    "PNPM_HOME",
    "YARN_PLUGINS",
    "YARN_RC_FILENAME",
    "YARN_YARN_PATH",
    "PIP_CONFIG_FILE",
    "UV_CONFIG_FILE",
    "UV_PYTHON",
    "VIRTUAL_ENV",
    "RUBYOPT",
    "RUBYLIB",
    "RUBYSHELL",
    "GEM_HOME",
    "GEM_PATH",
    "BUNDLE_GEMFILE",
    "BUNDLE_PATH",
    "PERL5OPT",
    "PERL5LIB",
    "PERL5DB",
    "PERLLIB",
    "PHPRC",
    "PHP_INI_SCAN_DIR",
    "LUA_INIT",
    "LUA_PATH",
    "LUA_CPATH",
    "ERL_FLAGS",
    "ERL_AFLAGS",
    "ERL_ZFLAGS",
    "ERL_LIBS",
    "R_PROFILE",
    "R_PROFILE_USER",
    "R_ENVIRON",
    "R_ENVIRON_USER",
    "JAVACMD",
    "JAVA_HOME",
    "JAVA_OPTS",
    "JAVA_TOOL_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "_JAVA_OPTIONS",
    "CLASSPATH",
    "MAVEN_OPTS",
    "MAVEN_ARGS",
    "MAVEN_USER_HOME",
    "M2_HOME",
    "GRADLE_OPTS",
    "GRADLE_USER_HOME",
    "DOTNET_STARTUP_HOOKS",
    "DOTNET_ADDITIONAL_DEPS",
    // Compilers and build tools. `GOAUTH` and `GOCACHEPROG` name programs.
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTDOC",
    "RUSTFLAGS",
    "RUSTDOCFLAGS",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "GOAUTH",
    "GOBIN",
    "GOCACHEPROG",
    "GOENV",
    "GOFLAGS",
    "GOPATH",
    "GOROOT",
    "GOTOOLCHAIN",
    "CC",
    "CXX",
    "CPP",
    "LD",
    "AR",
    "CFLAGS",
    "CPPFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "GCC_EXEC_PREFIX",
    "COMPILER_PATH",
    "LIBRARY_PATH",
    "CPATH",
    "C_INCLUDE_PATH",
    "CPLUS_INCLUDE_PATH",
    "MAKEFLAGS",
    "GNUMAKEFLAGS",
    "MAKEFILES",
    "CMAKE_TOOLCHAIN_FILE",
    "PKG_CONFIG",
    "PKG_CONFIG_PATH",
    // Agent CLIs and the sandbox's own paths. A config directory holds hooks.
    "CLAUDE_BIN_DIR",
    "CLAUDE_CLI_PATH",
    "CLAUDE_CODE_SHELL",
    "CLAUDE_CODE_SHELL_PREFIX",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_ENV_FILE",
    "CLAUDE_HOME",
    "CODEX_HOME",
    "PI_CODING_AGENT_DIR",
    "PLAYWRIGHT_BROWSERS_PATH",
    "PLAYWRIGHT_CLI_BIN",
    "PLAYWRIGHT_NODEJS_PATH",
    "RUNTIME_DIR",
    "SANDBOX_CLAUDE_EXECUTABLE_PATH",
    "SANDBOX_CODEX_EXECUTABLE_PATH",
    // Connections and trust. An AWS config file may name a
    // `credential_process`.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_HOME",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "OPENSSL_CONF",
    "OPENSSL_ENGINES",
    "OPENSSL_MODULES",
    "AWS_CA_BUNDLE",
    "AWS_CONFIG_FILE",
    "AWS_DATA_PATH",
    "AWS_PAGER",
    "AWS_SHARED_CREDENTIALS_FILE",
];

const PROCESS_CONTROL_PREFIXES: &[&str] = &[
    "BASH",
    "CORECLR_",
    "DYLD_",
    "GIT_CONFIG",
    "GIT_SSL_",
    "GIT_TRACE",
    "PNPM_CONFIG_",
    "TF_CLI_ARGS",
    "XDG_",
];

/// Names that point a tool at a server it downloads code from or sends its
/// credential to. `MOATLESS_API_URL` outranks `BACKEND_API_URL` in the `moat`
/// CLI, which sends the task token there.
const TOOL_ENDPOINT_KEYS: &[&str] = &[
    "AWS_ENDPOINT_URL",
    "BUN_CONFIG_REGISTRY",
    "COREPACK_NPM_REGISTRY",
    "DOCKER_CONFIG",
    "DOCKER_HOST",
    "GH_HOST",
    "GOINSECURE",
    "GONOSUMDB",
    "GOPRIVATE",
    "GOPROXY",
    "GOSUMDB",
    "KUBECONFIG",
    "MOATLESS_API_URL",
    "MVNW_REPOURL",
    "NPM_CONFIG_REGISTRY",
    "PIP_EXTRA_INDEX_URL",
    "PIP_FIND_LINKS",
    "PIP_INDEX_URL",
    "RUBYGEMS_HOST",
    "RUSTUP_DIST_SERVER",
    "RUSTUP_UPDATE_ROOT",
    "UV_DEFAULT_INDEX",
    "UV_EXTRA_INDEX_URL",
    "UV_FIND_LINKS",
    "UV_INDEX",
    "UV_INDEX_URL",
    "UV_PYTHON_INSTALL_MIRROR",
    "YARN_NPM_REGISTRY_SERVER",
    "YARN_REGISTRY",
];

/// Whether `key` decides what a process runs or loads, whatever its value.
///
/// No stored secret reaches a Task under such a name, whoever wrote it.
pub fn is_process_control_key(key: &str) -> bool {
    PROCESS_CONTROL_KEYS.contains(&key)
        || PROCESS_CONTROL_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
        // `PYTHONPATH`, `PYTHONSTARTUP`, …; not a `PYTHON_API_KEY`.
        || (key.starts_with("PYTHON") && !key.starts_with("PYTHON_"))
        // npm reads `NPM_CONFIG__AUTH` as `_auth`, its credential settings.
        || (key.starts_with("NPM_CONFIG_")
            && !key.starts_with("NPM_CONFIG__")
            && !is_tool_endpoint_key(key))
        // Most of Cargo's config names a program; a registry token does not.
        || key == "CARGO"
        || (key.starts_with("CARGO_") && !key.ends_with("_TOKEN") && !is_tool_endpoint_key(key))
}

/// Whether `key` picks the server a tool trusts.
///
/// Only an agent is refused one: a person's `PIP_INDEX_URL` commonly holds a
/// private registry's credential, and still reaches their Tasks.
pub fn is_tool_endpoint_key(key: &str) -> bool {
    TOOL_ENDPOINT_KEYS.contains(&key)
        || key.starts_with("AWS_ENDPOINT_URL_")
        || key.starts_with("SCCACHE_")
        || (key.starts_with("CARGO_REGISTR") && key.ends_with("_INDEX"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_start_or_load_code_are_process_control() {
        for key in [
            "PATH",
            "HOME",
            "LD_PRELOAD",
            "BASH_ENV",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_KEY_0",
            "GIT_SSH_COMMAND",
            "GH_PATH",
            "NODE_OPTIONS",
            "PYTHONSTARTUP",
            "NPM_CONFIG_SCRIPT_SHELL",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_REGISTRIES_ACME_CREDENTIAL_PROVIDER",
            "HTTPS_PROXY",
            "TAR_OPTIONS",
            "RIPGREP_CONFIG_PATH",
            "KUBECTL_EXTERNAL_DIFF",
            "KUBE_EDITOR",
            "PSQLRC",
            "PSQL_PAGER",
            "PSQL_EDITOR",
            "VIMINIT",
            "EXINIT",
            "HELM_PLUGINS",
            "AWS_PAGER",
            "ZIPOPT",
            "TF_CLI_ARGS_init",
        ] {
            assert!(is_process_control_key(key), "{key}");
        }
    }

    /// The keys `resolve_task_credentials` itself sends must pass, or a Task
    /// loses its commit author.
    #[test]
    fn credentials_and_the_backends_own_keys_are_not_process_control() {
        for key in [
            "GIT_TOKEN",
            "GIT_USER_NAME",
            "GIT_USER_EMAIL",
            "GIT_CO_AUTHOR",
            "GITHUB_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_PROMPT_CACHE_TTL",
            "LD_SDK_KEY",
            "NPM_TOKEN",
            "NPM_CONFIG__AUTH",
            "CARGO_REGISTRY_TOKEN",
            "CARGO_REGISTRIES_ACME_TOKEN",
            "PYTHON_API_KEY",
            "AWS_REGION",
            "TF_VAR_DB_PASSWORD",
            "TF_TOKEN_APP_TERRAFORM_IO",
            "PGPASSWORD",
            "RESTIC_PASSWORD",
            "PLAIN",
        ] {
            assert!(!is_process_control_key(key), "{key}");
            assert!(!is_tool_endpoint_key(key), "{key}");
        }
    }

    #[test]
    fn a_registry_url_is_an_endpoint_and_still_reaches_a_task() {
        for key in [
            "PIP_INDEX_URL",
            "NPM_CONFIG_REGISTRY",
            "CARGO_REGISTRIES_ACME_INDEX",
            "MOATLESS_API_URL",
        ] {
            assert!(is_tool_endpoint_key(key), "{key}");
            assert!(!is_process_control_key(key), "{key}");
        }
    }
}
