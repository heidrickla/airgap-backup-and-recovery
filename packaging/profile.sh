# shellcheck shell=bash
# Sourced by CI before it builds the packages. The package checks look at files, links, versions
# and that each program starts, which link-time optimization does not change, and that takes most
# of a release build. A package that will be installed comes from a run with the release input on
# (AIRGAP_RELEASE=true), which keeps the profiles in Cargo.toml.
if [ "${AIRGAP_RELEASE:-}" != true ]; then
  export CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16 CARGO_PROFILE_RELEASE_OPT_LEVEL=1
fi
