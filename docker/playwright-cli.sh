#!/bin/sh
# Wrapper for `playwright cli`, the agent-facing Playwright surface (1.62.0+).
#
# `--browser` is valid on `open` alone; every other subcommand exits with
# "Unknown option: --browser". The CLI defaults to the `chrome` channel at
# /opt/google/chrome/chrome, which this image does not install, so `open` must
# carry the flag and nothing else may.
#
# `open` on the default session joins the sandbox's shared browser, the one
# people can watch (`crates/sandbox/src/browser`). When the sandbox offers none,
# the CLI launches its own.

: "${PLAYWRIGHT_CLI_BIN:=/opt/playwright-packages/${PLAYWRIGHT_CLI_VERSION}/node_modules/.bin/playwright}"

if [ ! -x "$PLAYWRIGHT_CLI_BIN" ]; then
    echo "playwright-cli: no Playwright at $PLAYWRIGHT_CLI_BIN" >&2
    exit 127
fi

subcommand=
for arg in "$@"; do
    case "$arg" in
        -*) ;;
        *)
            subcommand=$arg
            break
            ;;
    esac
done

# Whether this `open` asks for nothing the shared browser cannot give it: a
# named session keeps its own browser, and a mode, a profile, a config file or a
# `PLAYWRIGHT_MCP_*` setting describes a browser to launch.
wants_shared_browser() {
    [ "${PLAYWRIGHT_CLI_SESSION:-default}" = default ] || return 1
    [ ! -e .playwright/cli.config.json ] || return 1
    [ ! -e "$HOME/.playwright/cli.config.json" ] || return 1
    ! env | grep -q '^PLAYWRIGHT_MCP_' || return 1
    for arg in "$@"; do
        case "$arg" in
            --browser=chromium | --idle-timeout | --idle-timeout=* | --json | --raw) ;;
            -*) return 1 ;;
        esac
    done
}

if [ "$subcommand" = open ]; then
    case " $* " in
        *" --browser"*) ;;
        *) set -- "$@" --browser=chromium ;;
    esac
    if wants_shared_browser "$@" \
        && endpoint=$(curl --silent --fail --max-time 12 --request POST \
            --unix-socket "${RUNTIME_DIR:-/run/moatless}/browser.sock" \
            --header "X-Task-Id: ${TASK_ID:-}" http://localhost/endpoint 2>/dev/null) \
        && [ -n "$endpoint" ]; then
        # ISOLATED gives the session a context of its own, so its cookies and
        # tabs go when it closes. Over CDP the CLI sets no idle timeout; this is
        # the hour it gives a headless browser it launched.
        export PLAYWRIGHT_MCP_CDP_ENDPOINT="$endpoint"
        export PLAYWRIGHT_MCP_ISOLATED=true
        export PLAYWRIGHT_MCP_IDLE_TIMEOUT=3600000
    fi
fi

exec xvfb-run --auto-servernum "$PLAYWRIGHT_CLI_BIN" cli "$@"
