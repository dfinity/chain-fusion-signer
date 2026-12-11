#!/bin/bash

POCKET_IC_SERVER_VERSION=16.1.0
UPGRADE_VERSIONS="v0.0.13,v0.0.19,v0.0.25"
SIGNER_CANISTER_WASM="signer.wasm"

if [ -f "./$SIGNER_CANISTER_WASM" ]; then
  echo "Use existing $SIGNER_CANISTER_WASM canister."
  # If a signer wasm file exists at the root, it will be used for the tests.
  export SIGNER_CANISTER_WASM_FILE="/$SIGNER_CANISTER_WASM"
else
  echo "Building signer canister."
  cargo build --locked --target wasm32-unknown-unknown --release -p signer
  # Otherwise, the new wasm file will be used.
  export SIGNER_CANISTER_WASM_FILE="/target/wasm32-unknown-unknown/release/$SIGNER_CANISTER_WASM"
fi

echo "Building test_proxy canister."
# Used by the integration tests to reach the signer through an inter-canister call.
cargo build --locked --target wasm32-unknown-unknown --release -p test_proxy

echo "Downloading third-party canisters."
# The tests load them from target/test-canisters/.
./scripts/download-test-canisters || {
  echo "ERROR: Failed to download the third-party canisters." >&2
  exit 1
}

# We use a previous version of the release to ensure upgradability

IFS=',' read -r -a versions <<<"$UPGRADE_VERSIONS"

for version in "${versions[@]}"; do
  UPGRADE_PATH="./signer-${version}.wasm.gz"

  if [ ! -f "$UPGRADE_PATH" ]; then
    curl -sSL "https://github.com/dfinity/chain-fusion-signer/releases/download/${version}/signer.wasm.gz" -o "$UPGRADE_PATH"
  fi
done

# Download PocketIC server

# The server only runs under the name `pocket-ic` or `pocket-ic-server`.
POCKET_IC_SERVER_PATH="target/pocket-ic"

if [ ! -d "target" ]; then
  mkdir "target"
fi

if [[ $OSTYPE == "linux-gnu"* ]] || [[ $RUNNER_OS == "Linux" ]]; then
  PLATFORM=linux
elif [[ $OSTYPE == "darwin"* ]] || [[ $RUNNER_OS == "macOS" ]]; then
  PLATFORM=darwin
else
  echo "OS not supported: ${OSTYPE:-$RUNNER_OS}"
  exit 1
fi

if "$POCKET_IC_SERVER_PATH" --version 2>/dev/null | grep -wq "$POCKET_IC_SERVER_VERSION"; then
  echo "PocketIC server $POCKET_IC_SERVER_VERSION already exists, skipping download."
else
  echo "Downloading PocketIC."
  curl -sSL https://github.com/dfinity/pocketic/releases/download/${POCKET_IC_SERVER_VERSION}/pocket-ic-x86_64-${PLATFORM}.gz -o ${POCKET_IC_SERVER_PATH}.gz
  gunzip -f ${POCKET_IC_SERVER_PATH}.gz
  chmod +x ${POCKET_IC_SERVER_PATH}
fi

export POCKET_IC_BIN="${PWD}/${POCKET_IC_SERVER_PATH}"
export POCKET_IC_MUTE_SERVER=""

# Run tests

echo "Running signer integration tests."
cargo test -p signer "${@}"
