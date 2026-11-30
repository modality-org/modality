#!/usr/bin/env bash
set -e
cd "$(dirname -- "$0")"

# View blocks in JSON format (without persistence)
# Useful for inspecting block data or piping to jq

NODE1_PEER_ID="12D3KooW9pte76rpnggcLYkFaawuTEs5DC5axHkg3cK3cewGxxHd"

modal net mining sync \
  --config ./configs/node2.json \
  --target /ip4/127.0.0.1/tcp/10201/ws/p2p/$NODE1_PEER_ID \
  --mode all \
  --format json
