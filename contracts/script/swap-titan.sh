#!/usr/bin/env bash
# Swaps through the PropAMMSwapper (test/mocks/PropAMMSwapper.sol) on mainnet with a bundle sent
# to Titan only: `make swap-titan`, or directly
#
#   contracts/script/swap-titan.sh <propamm> <tokenIn> <tokenOut> <amountIn> <minAmountOut> [blocks]
#
# Amounts in the tokens' base units. Signs with $PRIVATE_KEY, and the tokens out go to that same
# address. Approves the swapper for amountIn first when needed, as a plain transaction through
# $RPC. Then offers the swap to Titan for each of the next `blocks` blocks (default 10) and waits.
#
# Why a bundle to Titan: a PropAMM prices only from a registry update stamped with the current
# block, so a swap works only in a block that carries the maker's update ahead of it, which Titan
# builds. A transaction sent through a public RPC, or one that relays to several builders, lands
# wherever the next block is built and reverts outside Titan's. Titan never includes a bundle
# that would revert, so a miss (no Titan block, a price below minAmountOut) costs nothing.
set -euo pipefail

: "${PRIVATE_KEY:?export PRIVATE_KEY first}"
RPC=${RPC:-https://ethereum-rpc.publicnode.com}
TITAN=${TITAN:-https://rpc.titanbuilder.xyz}
# The PropAMMSwapper deployed on mainnet from this commit's contract.
SWAPPER=${SWAPPER:-0x40486115915531a67deffee1bcc4231ed70adda7}
PRIORITY_GWEI=${PRIORITY_GWEI:-1}
GAS_LIMIT=${GAS_LIMIT:-250000}

if [ $# -lt 5 ]; then
  sed -n '2,9p' "$0"
  exit 2
fi
propamm=$1 token_in=$2 token_out=$3 amount_in=$4 min_out=$5 blocks=${6:-10}

me=$(cast wallet address --private-key "$PRIVATE_KEY")
first() { awk '{print $1}'; } # cast prints "123 [1.23e2]"
# a >= b for uint256s in decimal, which overflow shell arithmetic: longer is larger, and at equal
# length the strings compare like the numbers.
ge() {
  if [ ${#1} -ne ${#2} ]; then [ ${#1} -gt ${#2} ]; else [[ ! "$1" < "$2" ]]; fi
}
balance_of() { cast call "$1" 'balanceOf(address)(uint256)' "$me" --rpc-url "$RPC" | first; }
send_ok() {
  [ "$(cast send "$@" --private-key "$PRIVATE_KEY" --rpc-url "$RPC" --json | jq -r .status)" = 0x1 ]
}

balance=$(balance_of "$token_in")
ge "$balance" "$amount_in" || {
  echo "$me holds $balance of $token_in, less than $amount_in"
  exit 1
}

allowance=$(cast call "$token_in" 'allowance(address,address)(uint256)' "$me" "$SWAPPER" --rpc-url "$RPC" | first)
if ! ge "$allowance" "$amount_in"; then
  # USDT refuses to move a non-zero allowance to another non-zero one.
  if [ "$allowance" != 0 ]; then
    send_ok "$token_in" 'approve(address,uint256)' "$SWAPPER" 0 || {
      echo "resetting the allowance failed"
      exit 1
    }
  fi
  echo "approving the swapper for $amount_in of $token_in"
  send_ok "$token_in" 'approve(address,uint256)' "$SWAPPER" "$amount_in" || {
    echo "the approval failed"
    exit 1
  }
fi

out_before=$(balance_of "$token_out")
deadline=$(($(date +%s) + 900))
nonce=$(cast nonce "$me" --rpc-url "$RPC")
base=$(cast base-fee --rpc-url "$RPC")
prio=$(cast to-wei "$PRIORITY_GWEI" gwei)
max_fee=$((base * 2 + prio))
raw=$(cast mktx "$SWAPPER" 'swap(address,address,address,uint256,uint256,address,uint256)' \
  "$propamm" "$token_in" "$token_out" "$amount_in" "$min_out" "$me" "$deadline" \
  --private-key "$PRIVATE_KEY" --chain 1 --nonce "$nonce" --gas-limit "$GAS_LIMIT" \
  --gas-price "$max_fee" --priority-gas-price "$prio" --rpc-url "$RPC")
# A typed transaction's hash is the hash of its encoding.
hash=$(cast keccak "$raw")
head=$(cast block-number --rpc-url "$RPC")
last=$((head + blocks))
echo "swap $hash from $me, nonce $nonce, offered to Titan for blocks $((head + 1)) to $last"

for i in $(seq 1 "$blocks"); do
  block=$(printf '0x%x' $((head + i)))
  answer=$(curl -s --max-time 10 -X POST "$TITAN" -H 'content-type: application/json' \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"eth_sendBundle\",\"params\":[{\"txs\":[\"$raw\"],\"blockNumber\":\"$block\"}]}")
  if [ -n "$(echo "$answer" | jq -r '.error // empty')" ]; then
    echo "Titan refused the bundle for block $((head + i)): $answer"
    exit 1
  fi
done

while :; do
  if receipt=$(cast receipt "$hash" --async --json --rpc-url "$RPC" 2>/dev/null) && [ -n "$receipt" ]; then
    block=$(echo "$receipt" | jq -r .blockNumber)
    builder=$(cast block "$block" -f extraData --rpc-url "$RPC" | cast to-ascii 2>/dev/null | tr -cd '[:print:]')
    echo "included in block $((block)) by $builder, status $(echo "$receipt" | jq -r .status)"
    echo "$token_out balance: $out_before before, $(balance_of "$token_out") after"
    exit 0
  fi
  if [ "$(cast block-number --rpc-url "$RPC")" -gt "$last" ]; then
    echo "not included by block $last: Titan built none of those blocks, or the swap would have"
    echo "reverted (below minAmountOut, past its deadline, no quote). Run it again."
    exit 1
  fi
  sleep 4
done
