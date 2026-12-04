# Network Partition and Recovery Example

This proposed example explores sequencer partitions and recovery. It is not currently a valid four-member consensus test (see fixture status below).

## Current fixture status

The checked-in `devnet3` network names **three** sequencers, and there is no
`node4` committee template. Starting another process does not add a voting
member. The numbered runners therefore **skip** this scenario (exit 77) until
a real four-member fixture is supplied; the existing process checks do not
prove the consensus-progress or safety claims below. Do not cite this example
as evidence of four-sequencer fault tolerance.

## Overview

Network partitions occur when sequencers become temporarily unreachable due to:
- Network failures or connectivity issues
- Node crashes or restarts
- Hardware failures
- Malicious actors attempting denial-of-service

This example simulates these scenarios and demonstrates how the consensus protocol maintains **safety** and **liveness** within Byzantine Fault Tolerance guarantees.

## Byzantine Fault Tolerance Background

### Key Concepts

**Byzantine Fault Tolerance (BFT)**: A system's ability to continue operating correctly even when some sequencers behave maliciously or fail arbitrarily.

**Safety**: The system never commits incorrect state or violates consensus rules. All honest sequencers agree on the same transaction order.

**Liveness**: The system continues to make progress and commit new transactions when possible.

**Byzantine Threshold**: Maximum number of faulty sequencers the system can tolerate:
- Formula: `f = (n - 1) / 3` where `n` is total sequencers
- For n=4: f=1 (can tolerate 1 Byzantine sequencer)
- For n=7: f=2 (can tolerate 2 Byzantine sequencers)

**Quorum**: Minimum sequencers needed for consensus decisions:
- Formula: `quorum = 2f + 1`
- For n=4, f=1: quorum = 3 sequencers
- This ensures at least `f+1` honest sequencers participate

### Why These Numbers?

The requirement of `n ≥ 3f + 1` comes from the need to:
1. Have enough honest sequencers to form quorum: `2f + 1`
2. Ensure quorum always contains `f + 1` honest sequencers
3. Tolerate up to `f` Byzantine sequencers

Example with n=4, f=1:
- Total sequencers: 4
- Byzantine sequencers: ≤1
- Honest sequencers: ≥3
- Quorum requirement: 3
- Result: Quorum is guaranteed to have at least 2 honest sequencers

## Test Scenarios

### Network Configuration

This example uses a 4-sequencer network:
- **n = 4** sequencers (node1, node2, node3, node4)
- **f = 1** Byzantine tolerance
- **Quorum = 2f + 1 = 3** sequencers required

### Scenario 1: Single Node Partition (Within Tolerance)

**What happens:**
- One sequencer (node4) is killed to simulate network partition
- Three sequencers remain active
- Network has exactly the quorum requirement (3 sequencers)

**Expected behavior:**
- ✓ Consensus continues with 3 sequencers
- ✓ Transactions can still be committed
- ✓ System demonstrates liveness
- ✓ Remaining sequencers maintain consistent state

**Why it works:**
With 3 active sequencers and quorum = 3, the network has exactly enough sequencers to continue consensus. This demonstrates tolerance of `f=1` failures.

### Scenario 2: Node Recovery and Catch-up

**What happens:**
- Previously partitioned node (node4) is restarted
- Node rejoins the network
- Node synchronizes missed state

**Expected behavior:**
- ✓ Node successfully reconnects to peers
- ✓ Node syncs blocks and state from active sequencers
- ✓ Node resumes participation in consensus
- ✓ Network returns to full strength (4 sequencers)

**Why it matters:**
This demonstrates the network's self-healing properties. Sequencers can temporarily fail and recover without manual intervention or state corruption.

### Scenario 3: Two-Node Partition (Exceeds Threshold)

**What happens:**
- Two sequencers (node3 and node4) are killed
- Only two sequencers remain active
- Network has fewer than quorum requirement (2 < 3)

**Expected behavior:**
- ✗ Consensus CANNOT continue
- ✓ No transactions are committed (safety maintained)
- ✓ System does not violate consistency
- ✓ Demonstrates Byzantine threshold enforcement

**Why it fails safely:**
With only 2 sequencers, the network cannot form a quorum of 3. This is **correct behavior** - the system prioritizes safety over liveness. It's better to halt than to risk committing inconsistent state.

### Scenario 4: Full Network Recovery

**What happens:**
- Both partitioned nodes (node3 and node4) are restarted
- All four sequencers become active again
- Network exceeds quorum requirement (4 > 3)

**Expected behavior:**
- ✓ Both nodes successfully rejoin
- ✓ Quorum is restored
- ✓ Consensus resumes normal operation
- ✓ Transactions can be committed again

**Why it works:**
Once quorum is restored, the network automatically resumes consensus. The BFT protocol ensures all sequencers converge to the same state without manual intervention.

## Running the Examples

### Prerequisites

- Build the `modal` CLI:
  ```bash
  cd ../../../rust
  cargo build --package modal
  ```

### Run Individual Scripts

1. **Start the 4-sequencer network:**
   ```bash
   ./01-run-node1.sh &  # Terminal 1
   ./02-run-node2.sh &  # Terminal 2
   ./03-run-node3.sh &  # Terminal 3
   ./04-run-node4.sh &  # Terminal 4
   ```

2. **Check network connectivity:**
   ```bash
   ./08-check-connectivity.sh
   ```

3. **Simulate single node partition:**
   ```bash
   ./05-partition-single-node.sh <node4_pid>
   ```

4. **Recover the partitioned node:**
   ```bash
   ./07-recover-node.sh 4
   ```

5. **Simulate two-node partition:**
   ```bash
   ./06-partition-two-nodes.sh <node3_pid> <node4_pid>
   ```

### Run Automated Test Suite

Run all scenarios automatically with assertions:

```bash
./test.sh
```

The test suite will:
- Start all 4 sequencers
- Verify network health
- Simulate single-node partition
- Demonstrate continued consensus
- Recover the partitioned node
- Simulate two-node partition
- Show consensus halt (safety)
- Recover all nodes
- Verify full network recovery

## Key Observations

### What This Demonstrates

1. **Byzantine Tolerance**: System tolerates up to `f=1` sequencer failures
2. **Safety Guarantees**: No commits without quorum (prevents inconsistency)
3. **Liveness Guarantees**: Progress continues when quorum exists
4. **Automatic Recovery**: Sequencers rejoin and sync automatically
5. **Threshold Enforcement**: System correctly enforces BFT limits

### What This Simulates

These partition scenarios are analogous to Byzantine behaviors:

| Scenario | Byzantine Analogy |
|----------|------------------|
| Single node partition | One sequencer goes offline (withholding) |
| Two-node partition | Multiple sequencers fail (exceeds threshold) |
| Node recovery | Failed sequencer recovers and resyncs |
| Slow node rejoin | Sequencer catching up after being offline |

### Differences from True Byzantine Tests

**What's tested here:**
- Observable network-level behavior
- Quorum enforcement
- Recovery mechanisms
- State synchronization

**What's NOT tested here:**
- Equivocation (conflicting certificates from same sequencer)
- Sophisticated Byzantine attacks
- Internal consensus state manipulation
- Reputation system dynamics

For precise Byzantine attack simulations (equivocation, sophisticated withholding), see the Rust unit tests:
- `rust/modality-sequencer-consensus/tests/byzantine_equivocation_tests.rs`
- `rust/modality-sequencer-consensus/tests/byzantine_withholding_tests.rs`

## Understanding the Results

### Success Case (Single Node Partition)

```
Network Status:
  Total sequencers: 4
  Active sequencers: 3
  Byzantine sequencers: 1 (offline)
  Quorum requirement: 3
  Can commit: YES ✓
```

The network continues because `active (3) ≥ quorum (3)`.

### Failure Case (Two Node Partition)

```
Network Status:
  Total sequencers: 4
  Active sequencers: 2
  Byzantine sequencers: 2 (offline)
  Quorum requirement: 3
  Can commit: NO ✗
```

The network halts because `active (2) < quorum (3)`. This is **correct** - safety is preserved.

## Related Examples

- **01-ping-node**: Basic network connectivity
- **03-run-devnet3**: Running a multi-sequencer devnet
- **04-sync-miner-blocks**: Block synchronization between nodes
- **05-mining**: Transaction ordering and block production

## Further Reading

- [Modality Network Documentation](../../../docs/network.md)
- [Byzantine Fault Tolerance Background](https://en.wikipedia.org/wiki/Byzantine_fault_tolerance)
- [Practical Byzantine Fault Tolerance (PBFT)](http://pmg.csail.mit.edu/papers/osdi99.pdf)
- [Narwhal and Tusk: A DAG-based Mempool and Efficient BFT Consensus](https://arxiv.org/abs/2105.11827)

## Troubleshooting

### Network doesn't start

- Check that ports 10301, 10302, 10303 are available
- Ensure no previous test nodes are running: `modal local killall-nodes --dir . --force`
- Clear tmp directory: `rm -rf ./tmp`

### Nodes don't reconnect after recovery

- Wait 10-15 seconds for gossip protocol to propagate
- Check node logs in `./tmp/test-logs/`
- Verify bootstrapper addresses in node configs

### Tests fail intermittently

- Network consensus is inherently asynchronous
- Increase sleep timers in test.sh if nodes need more time
- Check system resources (CPU, memory) for node processes

## Cleanup

Stop all test nodes:
```bash
modal local killall-nodes --dir . --force
rm -rf ./tmp
```

