---
sidebar_position: 8
title: Wallet Commands
---

# Wallet Commands (`modal wallet`)

A wallet is a contract whose id is your key's id and which only that key can
extend. Its genesis names the key as the one signer (`/signers/1.id`) with
the rule `always([-signed_by(/signers/1.id)] false)`, so the network refuses
any commit your key did not sign. The signer is fixed when the wallet is
made: keep the key, or the wallet is lost with it.

Your address is your key's id. Anyone can send to it before your wallet is
on the network. Receiving is a commit: one `RECV` per `SEND`, stating what
it takes, signed by your key. `modal wallet recv` writes them for you.

Full wrapper only (`cargo build -p modal`).

## Create

```bash
modal wallet create [--key <PASSFILE>] [--dir <DIR>] [--remote <MULTIADDR>]
```

| Option | Description |
|--------|-------------|
| `--key <PASSFILE>` | Your key: a passfile path or identity name. Default: a new key written to `<dir>/owner.mod_passfile` |
| `--dir <DIR>` | Wallet directory. Default: `~/.modality/wallet` (`$MODALITY_HOME/.modality/wallet` when set) |
| `--remote <MULTIADDR>` | The node the wallet reads from and pushes to. Default: a testnet bootstrapper |
| `--output <FORMAT>` | `text` or `json` |

If the network already holds a contract at your key's id, `create` copies it
instead of making a second genesis, which the network would refuse. Run it
with the same key on a new machine to get your wallet back.

A miner's blocks nominate its node's peer id, so the node's key makes the
wallet that holds its MOD:

```bash
modal wallet create --key ./my-node/node.modal_passfile --dir ./my-node-wallet
```

## Address, balance, incoming

```bash
modal wallet address
modal wallet balance
modal wallet incoming
```

`balance` shows what the wallet holds, in whole units when the asset gives
`decimals`, and how many sends wait to be received. `incoming` lists each
waiting `SEND`: amount, asset, sender, and the `SEND` commit and index. Both
read the remote node's `/contract/account`, so a send counts once it is
sequenced there.

## Receive a payment

Create a wallet, then give its address to the sender. The address is the key's
id; the sender can pay it even before the wallet's genesis is on the network.
Keep `./alice-wallet/owner.mod_passfile` private.

```bash
modal wallet create --dir ./alice-wallet
modal wallet address --dir ./alice-wallet
```

After a funded sender has sent MOD to that address and the network has
sequenced the `SEND`, inspect and claim it:

```bash
modal wallet incoming --dir ./alice-wallet
modal wallet recv --dir ./alice-wallet
modal wallet balance --dir ./alice-wallet
```

`incoming` lists sequenced sends waiting for a `RECV`; it can be empty while a
new `SEND` is still being sequenced. `recv` makes one signed `RECV` per waiting
send and pushes every commit the remote has not taken (including the wallet's
genesis on the first push). A pushed `RECV` is not yet spendable: check
`balance` again after the network sequences it. A send this copy already
receives is skipped, so running `recv` again before the first batch is
sequenced does not receive twice.

For mined MOD, create the wallet with your **node's key** instead of a new key,
then use the same `incoming` → `recv` → `balance` sequence after the network
mints the reward. See [Join the public testnet](join-testnet.md#take-your-mod).

## Send

```bash
modal wallet send --to <CONTRACT_ID> --amount <AMOUNT> [--asset MOD]
modal wallet send --to <CONTRACT_ID> --amount 2.5 --asset tok --asset-contract <CREATOR_ID>
```

| Option | Description |
|--------|-------------|
| `--to <CONTRACT_ID>` | Who to pay |
| `--amount <AMOUNT>` | In whole units, to the asset's `decimals` (e.g. `1.5`) |
| `--asset <ASSET>` | `MOD` (the default), or an asset id with `--asset-contract` |
| `--asset-contract <ID>` | The contract that created the asset; not needed for MOD |
| `--memo <MEMO>` | A note for the receiver |
| `--tip <UNITS>` | A tip per gas, to be ordered sooner when rounds are full |

`send` refuses an amount the wallet does not hold, one finer than the
asset's decimals, and one that is not a multiple of its divisibility. The
receiver takes the payment with a `RECV` (`modal wallet recv`).

## Faucet

```bash
modal wallet faucet [--faucet <CONTRACT_ID>]
```

Claims 10 testnet MOD from the testnet faucet, once per key, without
mining. The faucet is a contract nobody owns. Its rules let a key register
itself (only with that key's signature), then send itself exactly the posted
drip, once. `faucet` registers your wallet's key, sends the drip to your
wallet, waits for the network to sequence both, then receives it as
`recv` does. If another claim is sequenced first, it starts over from the
faucet's new head.

| Option | Description |
|--------|-------------|
| `--faucet <CONTRACT_ID>` | Another faucet. Default: the testnet's (`faucet_contract` in its network config) |
| `--wait <SECONDS>` | How long to wait for each step to be sequenced (default 300) |

A key that has claimed gets nothing more. An empty faucet refuses the claim
until someone funds it. Anyone can fund it: send it MOD, then commit the
`RECV` in a copy of the faucet. A funding commit may only receive.

## Common options

`address`, `balance`, `incoming`, `recv`, `send` and `faucet` take `--dir`,
`--remote` (use another node this once) and `--output json`.

See [The MOD Contract](../concepts/mod-contract.md) for how MOD reaches a
miner's address.
