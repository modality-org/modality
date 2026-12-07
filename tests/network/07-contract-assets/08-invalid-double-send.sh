#!/usr/bin/env bash
set -e

# This fixture can prove a local rejection only. A successful `contract push`
# acknowledges submission, not sequencer application, so it is not evidence
# that consensus rejected an invalid SEND.
cd tmp/alice
bob_contract_id=$(cd ../bob && modal contract id)

if result=$(modal contract commit \
  --method send \
  --asset-id my_token \
  --to-contract "$bob_contract_id" \
  --amount 1500000 2>&1); then
    echo "SKIP: oversized SEND was accepted locally; this fixture cannot prove sequencer rejection" >&2
    exit 77
fi

if [[ "$result" != *"Insufficient balance"* ]]; then
    echo "FAIL: oversized SEND failed for a reason other than insufficient balance:" >&2
    echo "$result" >&2
    exit 1
fi

echo "PASS: local validation rejected the oversized SEND for insufficient balance"
