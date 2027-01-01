#!/usr/bin/env bash
# Negative cases below must FAIL evaluation (option type errors raised by the
# module system, and cross-field checks from `config.assertions` in
# modules/home.nix); the true-branch cases must evaluate cleanly. A source
# guard also rejects any pure-eval-fragile filesystem builtin in
# modules/home.nix before evaluation starts. Run from anywhere; the script
# changes to the repository root before evaluating.
#
# Every nix invocation passes --impure. `nix eval` is pure by default, and in
# pure mode the relative path literal `./tests/eval-check.nix` is rejected: it
# resolves to an absolute path outside the Nix store, and absolute path access
# is forbidden. The harness file also imports ../modules/home.nix by path, so
# the whole file tree needs impure path access. The impure steps are limited to
# reading local files; nixpkgs and home-manager are fetched with
# fetchTarball hashes in tests/eval-check.nix.
#
# The first run downloads those tarballs (~55 MB, cached afterwards). To
# evaluate against different sources, export MQTT2DBUS_NIXPKGS /
# MQTT2DBUS_HOME_MANAGER as nix expressions before running (a store or
# filesystem path literal is a valid one); they are interpolated into the
# harness argument set.
#
# Harness contract (tests/eval-check.nix, expectFailure mode): the eval error
# propagates unguarded, so a rejected config makes nix exit non-zero with the
# error text on stderr, and a config that evaluates exits 0. Every case runs
# with --show-trace so module-system errors carry the option path. Expected
# reasons are matched against the error text with the trace frames stripped
# (source echoes contain literal strings from modules/home.nix and would
# match assertion messages that never fired). A passing case prints only the
# verdict and the matched alternative; export VERBOSE=1 to also dump the
# trace.
set -u
cd "$(dirname "$0")/.." || exit

fail=0
total=0
failed_list=""

# Optional source overrides, interpolated into the harness argument set.
src_overrides=""
if [ -n "${MQTT2DBUS_NIXPKGS:-}" ]; then
  src_overrides="${src_overrides} nixpkgsSrc = ${MQTT2DBUS_NIXPKGS};"
fi
if [ -n "${MQTT2DBUS_HOME_MANAGER:-}" ]; then
  src_overrides="${src_overrides} home-managerSrc = ${MQTT2DBUS_HOME_MANAGER};"
fi

# Indent harness output so it reads as part of a failure block.
show() {
  sed 's/^/    | /'
}

# reason_matches <output> <alternatives>
# Prints the first '|'-separated alternative that <output> contains and
# returns 0; returns 1 when none match. Comparison is literal (no globbing),
# so messages may contain quotes and punctuation.
reason_matches() {
  local out="$1"
  local alternatives
  local alternative
  alternatives="${2//'|'/$'\n'}"
  while IFS= read -r alternative; do
    [ -n "${alternative}" ] || continue
    case "${out}" in
    *"${alternative}"*)
      printf '%s\n' "${alternative}"
      return 0
      ;;
    esac
  done <<<"${alternatives}"
  return 1
}

# error_summary: reads nix eval output on stdin and drops the --show-trace
# frame lines (numbered source echoes, caret markers, and "at <location>:"
# lines), keeping the error: lines and the message text. Trace source echoes
# contain literal strings from modules/home.nix, including assertion messages
# that did not fire, so expectations must be matched against the stripped
# text to stay binding.
error_summary() {
  awk '
    /^[[:space:]]*[0-9]+[[:space:]]*\|/ { next }
    /^[[:space:]]*\|/ { next }
    /^[[:space:]]*at [^[:space:]]/ { next }
    { print }
  '
}

# Positive control: the harness must succeed on the valid example config and
# print the evaluated options. Without this, a broken harness could make
# every negative case below look "rejected" for the wrong reason.
if ! out=$(nix eval --impure --expr "(import ./tests/eval-check.nix) { ${src_overrides} }" 2>&1); then
  echo "FAIL (positive control: harness itself failed to evaluate):"
  printf '%s\n' "${out}" | show
  exit 1
fi
case "${out}" in
*execStart*) ;;
*)
  echo "FAIL (positive control: output missing execStart):"
  printf '%s\n' "${out}" | show
  exit 1
  ;;
esac
# nix eval reports errors on stderr and exits non-zero, but a successful run
# can still print diagnostics; treat any error text here as a harness failure
# rather than a clean positive control.
case "${out}" in
*error:*)
  echo "FAIL (positive control: output contains an error):"
  printf '%s\n' "${out}" | show
  exit 1
  ;;
esac
echo "ok (positive control evaluated)"

# Source guard: modules/home.nix must not run filesystem checks on
# user-supplied paths. Under the pure evaluation that flake commands
# enforce, builtins.pathExists silently returns false for out-of-store
# paths and builtins.readDir throws, so such checks are unreliable for
# runtime paths (e.g. /run/secrets/...) that are read on the service host.
# This guard fails if any such builtin reappears in the module source,
# independent of how the nix commands below happen to evaluate.
# lib.fileExists is covered because nixpkgs defines it in terms of
# builtins.pathExists.
if grep -nE 'builtins\.(pathExists|readDir|filterSource|readFileType)|lib\.fileExists' modules/home.nix; then
  echo "FAIL (modules/home.nix contains a pure-eval-fragile filesystem check)"
  exit 1
fi
echo "ok (no pure-eval-fragile filesystem checks in modules/home.nix)"

# builtins.readFile is permitted only to copy the path-typed configFile
# option into the Nix store at evaluation time; every other read would
# be a runtime-path check of the kind guarded above.
if grep -n 'builtins\.readFile' modules/home.nix | grep -v 'builtins\.readFile cfg\.configFile'; then
  echo "FAIL (builtins.readFile used for something other than cfg.configFile)"
  exit 1
fi
echo "ok (builtins.readFile used only for cfg.configFile materialization)"

# check <description> <expected reason> <module> [harness args]
# <expected reason> is a substring the rejection message must contain; use
# '|' to accept any of several wordings (used where the module system's error
# text depends on the nixpkgs version, or where more than one assertion
# fires). [harness args] is appended to the harness argument set, for cases
# that change the fixture itself instead of adding a module.
check() {
  local desc="$1"
  local expected="$2"
  local module="$3"
  local harness_args="${4:-}"
  local out summary matched
  total=$((total + 1))
  if out=$(nix eval --impure --show-trace --expr "(import ./tests/eval-check.nix) {
        expectFailure = true;
        extraModules = [ ${module} ];
        ${harness_args}
        ${src_overrides}
      }" 2>&1); then
    # Exit 0: the config evaluated, so the rejection this case asserts did
    # not fire.
    echo "FAIL (config evaluated but should have been rejected): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
  fi
  summary=$(printf '%s\n' "${out}" | error_summary)
  # A syntax error means the harness built an invalid expression; nix never
  # evaluated the config, so this is a harness defect, not a rejection.
  case "${summary}" in
  *"syntax error"*)
    echo "FAIL (harness itself errored, config never evaluated): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
    ;;
  esac
  if matched=$(reason_matches "${summary}" "${expected}"); then
    echo "ok (rejected as expected): ${desc}"
    echo "    matched: ${matched}"
    if [ "${VERBOSE:-0}" = "1" ]; then
      printf '%s\n' "${out}" | show
    fi
  else
    echo "FAIL (rejected for an unexpected reason): ${desc}"
    echo "    expected reason contains: ${expected}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
  fi
}

# Option type errors: the module system rejects the config before any assertion
# message is produced, so the expected reason names the offending option or
# value.

check "topic missing required title" \
  ".title' was accessed but has no value defined" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; body = "b"; } ]; }'

check "retain = \"middle\" (not first/last)" \
  'one of "first", "last"|middle' \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b"; retain = "middle"; } ]; }'

check "unknown attr appNamee on a topic" \
  "appNamee" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b"; appNamee = "x"; } ]; }'

check "ignore value is a string, not a list of strings" \
  "ignore" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b"; ignore = { "after.data.person" = "me"; }; } ]; }'

check "ignore is a list, not an attrset" \
  "ignore" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b"; ignore = [ "after.data.person" ]; } ]; }'

# lib.types.port accepts 0-65535, so port 0 is legal; an out-of-range port
# is what the port type actually rejects.
check "mqtt.port = 70000 (outside 0-65535)" \
  "16 bit unsigned integer|70000" \
  '{ config.services.mqtt2dbus.mqtt.port = 70000; }'

# check_accepts <description> <module>
# The config produced by <module> must evaluate cleanly (exit 0, no error
# text). Covers the true branch of the mqtt.passwordFile assertions: every
# check on the value must hold and no filesystem check may reject it.
check_accepts() {
  local desc="$1"
  local module="$2"
  local out
  total=$((total + 1))
  if ! out=$(nix eval --impure --show-trace --expr "(import ./tests/eval-check.nix) {
        extraModules = [ ${module} ];
        ${src_overrides}
      }" 2>&1); then
    echo "FAIL (config was rejected but must evaluate): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
  fi
  case "${out}" in
  *error:*)
    echo "FAIL (evaluation succeeded but output contains error text): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
    ;;
  esac
  case "${out}" in
  *passwordFile*)
    echo "ok (true branch evaluated): ${desc}"
    ;;
  *)
    echo "FAIL (output missing passwordFile; the fixture may not have applied): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    ;;
  esac
}

# True branch of the mqtt.passwordFile assertions: an absolute, quote-free
# passwordFile must evaluate cleanly. The file does not exist on the eval
# host, and the module does no filesystem check, so evaluation must not
# depend on it. If a pure-eval-fragile check such as builtins.pathExists is
# reintroduced, pathExists is false for a missing file even under --impure
# (and false under pure evaluation even when the file exists), so the
# config is rejected and this case fails.
check_accepts "passwordFile whose file does not exist on the eval host" \
  '{ config.services.mqtt2dbus.mqtt.passwordFile = "/run/mqtt2dbus-does-not-exist/password"; }'

# check_config_file <description> <fixture> <expected extension>
# The config produced with the named tests/fixtures fixture must evaluate
# cleanly, and its ExecStart must reference the materialized store copy
# (first --config-file argument, extension preserved) rather than the raw
# fixture path, followed by the stable generated-config.toml second flag.
# The ExecStart shape is enforced by the harness itself; this wrapper
# additionally requires the materialized store copy (first --config-file
# argument, named mqtt2dbus-config.<extension>) and the stable
# generated-config.toml second flag to be present, the raw fixture path to
# be absent, and exactly one --config-file store-path flag: a generated
# config passed as a store path would be a second such flag. A bare
# mqtt2dbus-config.json rejection would be wrong here, since a .json
# configFile is legitimately materialized under that name.
check_config_file() {
  local desc="$1"
  local fixture="$2"
  local extension="$3"
  local out
  total=$((total + 1))
  if ! out=$(nix eval --impure --show-trace --expr "(import ./tests/eval-check.nix) {
        configFile = \"${fixture}\";
        ${src_overrides}
      }" 2>&1); then
    echo "FAIL (configFile fixture was rejected but must evaluate): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
  fi
  case "${out}" in
  *error:*)
    echo "FAIL (evaluation succeeded but output contains error text): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
    ;;
  esac
  # The first --config-file argument is the materialized user file: a
  # store path named mqtt2dbus-config.<extension>, extension preserved.
  case "${out}" in
  *'--config-file /nix/store/'*'-mqtt2dbus-config.'"${extension}"*)
    ;;
  *)
    echo "FAIL (ExecStart missing --config-file /nix/store/ materialized mqtt2dbus-config.${extension} first flag): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
    ;;
  esac
  case "${out}" in
  *fixtures/empty*)
    echo "FAIL (ExecStart leaks the raw fixture path): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
    ;;
  esac
  # The second --config-file argument (the generated TOML) must be the
  # stable path under the XDG config home, quoted (in nix eval's JSON
  # output the embedded quotes appear escaped) or unquoted.
  local stable="/home/mqtt2dbus-test/.config/mqtt2dbus/generated-config.toml"
  case "${out}" in
  *'--config-file \"'"${stable}"'\"'*|*'--config-file '"${stable}"*)
    ;;
  *)
    echo "FAIL (ExecStart missing stable generated-config.toml second flag): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
    ;;
  esac
  # Exactly one --config-file argument may be a store path: the
  # materialized user file. A generated config passed as a store path
  # (e.g. a second --config-file /nix/store/...mqtt2dbus-config.json)
  # would make this count two, for either fixture extension. The count
  # is scoped to the flag prefix so the generatedSource store path in
  # the harness output, which is not a --config-file flag, is ignored.
  local store_flag_count
  store_flag_count=$(printf '%s\n' "${out}" | grep -F -o -- '--config-file /nix/store/' | wc -l)
  if [ "${store_flag_count}" -ne 1 ]; then
    echo "FAIL (ExecStart must have exactly one --config-file store-path flag (the materialized user file), got ${store_flag_count}): ${desc}"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - ${desc}"$'\n'
    return
  fi
  echo "ok (configFile materialized into the store): ${desc}"
}

check_config_file "configFile .toml is materialized into the Nix store" "toml" "toml"
check_config_file "configFile .json is materialized into the Nix store" "json" "json"

# Bare case: with mqtt, settings, and topics all empty the generated config
# is empty, so ExecStart carries no --config-file flags and no generated
# config file is installed.
total=$((total + 1))
if ! out=$(nix eval --impure --show-trace --expr "(import ./tests/eval-check.nix) { emptyGenerated = true; ${src_overrides} }" 2>&1); then
  echo "FAIL (bare empty-generated case was rejected but must evaluate):"
  printf '%s\n' "${out}" | show
  fail=$((fail + 1))
  failed_list="${failed_list}  - bare empty-generated case"$'\n'
else
  case "${out}" in
  *error:*)
    echo "FAIL (bare empty-generated evaluation output contains error text):"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - bare empty-generated case"$'\n'
    ;;
  *'--config-file'*)
    echo "FAIL (bare empty-generated ExecStart still has --config-file flags):"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - bare empty-generated case"$'\n'
    ;;
  *generated-config.toml*)
    echo "FAIL (bare empty-generated output still references a generated config file):"
    printf '%s\n' "${out}" | show
    fail=$((fail + 1))
    failed_list="${failed_list}  - bare empty-generated case"$'\n'
    ;;
  *)
    echo "ok (bare empty-generated case emits no --config-file flags)"
    ;;
  esac
fi

check "configFile with unsupported .txt extension" \
  "configFile must have a .toml or .json extension" \
  "" \
  'configFile = "txt";'

# Assertion-driven cases: each declares the exact message the assertion in
# modules/home.nix carries.

check "action with both navigate and exec" \
  "each action must have exactly one of" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b";
      actions = [ { label = "l"; navigate = "https://x/"; exec = { command = "c"; }; } ]; } ]; }'

check "action with both navigate and publish" \
  "each action must have exactly one of" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b";
      actions = [ { label = "l"; navigate = "https://x/"; publish = { topic = "home/door/set"; payload = "unlock"; }; } ]; } ]; }'

check "action with both exec and publish" \
  "each action must have exactly one of" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b";
      actions = [ { label = "l"; exec = { command = "c"; }; publish = { topic = "home/door/set"; payload = "unlock"; }; } ]; } ]; }'

check "action with label but no variant" \
  "each action must have exactly one of" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b";
      actions = [ { label = "l"; } ]; } ]; }'

check "exec without command" \
  "exec'.'command|exec.command" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b";
      actions = [ { label = "l"; exec = { args = [ "y" ]; }; } ]; } ]; }'

check "publish without payload" \
  "publish'.'payload|publish.payload" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b";
      actions = [ { label = "l"; publish = { topic = "home/door/set"; }; } ]; } ]; }'

check "renotifyOn without eventKey" \
  "topic 'renotifyOn' requires 'eventKey'" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b"; renotifyOn = [ "after.id" ]; } ]; }'

check "retain without eventKey" \
  "topic 'retain' requires 'eventKey'" \
  '{ config.services.mqtt2dbus.topics = [ { match = "a"; title = "t"; body = "b"; retain = "first"; } ]; }'

check "tls fields without caCert" \
  "mqtt.tls.caCert is required when any TLS field is set" \
  '{ config.services.mqtt2dbus.mqtt.tls = { pkcs12 = "/id.p12"; pkcs12Password = "s"; }; }'

check "tls cert without key" \
  "mqtt.tls.cert and mqtt.tls.key must both be set or both absent" \
  '{ config.services.mqtt2dbus.mqtt.tls = { caCert = "/ca.pem"; cert = "/cert.pem"; }; }'

check "pkcs12 together with cert/key" \
  "mqtt.tls.pkcs12 is mutually exclusive with cert/key" \
  '{ config.services.mqtt2dbus.mqtt.tls = { caCert = "/ca.pem"; cert = "/cert.pem";
      key = "/key.pem"; pkcs12 = "/id.p12"; pkcs12Password = "s"; }; }'

check "pkcs12 without pkcs12Password" \
  "mqtt.tls.pkcs12Password is required when pkcs12 is set" \
  '{ config.services.mqtt2dbus.mqtt.tls = { caCert = "/ca.pem"; pkcs12 = "/id.p12"; }; }'

check "passwordFile that is not an absolute path" \
  "mqtt.passwordFile must be an absolute path" \
  '{ config.services.mqtt2dbus.mqtt.passwordFile = "secrets/mqtt2dbus-password"; }'

# The expected reason covers the single-quote check; the module does not
# inspect the path, so the file's presence is irrelevant.
check "passwordFile containing a single quote" \
  "must not contain a single quote" \
  '{ config.services.mqtt2dbus.mqtt.passwordFile = "/tmp/mqtt2dbus'\''pass"; }'

check "password and passwordFile both set" \
  "mqtt.password and mqtt.passwordFile are mutually exclusive" \
  '{ config.services.mqtt2dbus.mqtt = { password = "p"; passwordFile = "/tmp/mqtt2dbus-password"; }; }'

# Covers the tlsBackend assertion: with packageSet = false the fixture leaves
# `package` at its null default and backendPackages is empty, so the config
# must be rejected instead of failing later on the missing attribute lookup.
check "enable with no package and empty backendPackages" \
  "no package available for tlsBackend" \
  "" \
  "packageSet = false;"

if [ "${fail}" -eq 0 ]; then
  echo "all ${total} cases passed"
else
  echo "${fail} of ${total} cases failed:"
  printf '%s' "${failed_list}"
  exit 1
fi
