# Yakuza security core

Code written in [Rattle](https://github.com/anthropics/rattle) and checked against its contracts.
Rattle is a research preview that its authors say is not for production use; see the threat model.

| Crate | What it does |
|---|---|
| `verdict/` | Decides whether the guest agent may run a request, and reads the policy. Deny by default. |
| `verdictd/` | Serves that decision to the process that starts it. |
| `ledger/` | Chains a record of each action and its verdict, so that a change shows. |
| `ledger_verify/` | Checks a ledger segment against a checkpoint, offline. |
| `ledger_proof/` | Proves with Expander that a segment leads from one checkpoint to another. |
| `anchor/` | Decides whether the anchors read from other chains hold for a ledger. |
| `anchor_verify/` | Checks a ledger segment against files of anchors, offline. |
| `anchor_solana/` | Writes anchors to Solana devnet and reads back the ones the anchoring key wrote. |
| `anchor_icp/` | A canister that keeps anchors on the Internet Computer, and the script that writes and reads them. |
| `admission/` | Decides whether the owner's grants and revocations admit a deploy. |
| `admission_verify/` | Checks a deploy against files of those statements, offline. |
| `chainfile/` | Reads the one file per chain that the two offline checkers take. |
| `solana_memo/` | Parses a Solana transaction and gives the memos a key signed, for both checkers. |
| `policy/` | The method list and the rules that a gated guest image ships. |
| `ffi/` | The proved marshalling and decoding of the Phase 16 foreign-function layer: the lossless error model, the exit and KVM-exit structures, the handle state machine. See `ffi/README.md`. |
| `ffi_shim/` | That layer's listed foreign calls (spawn, confine-and-exec, mappings, the named KVM operations, SCM_RIGHTS fd passing) as contracts over the smallest C that can perform them, with the inventory as data in `FFI-LIST.txt`. |
| `ffi_probe/` | The proved program that carries the layer's axioms and runs its host-independent cases. |
| `ffi_selftest/` | The unproved shell that runs the real foreign side end to end in CI. |
| `ffi_false_contract/` | A deliberately false contract whose build must fail; CI builds it alone and requires the failure. |

The guest agent calls it when built with `YAKUZA_VERDICT=yes` (cargo feature `yakuza-verdict`); the
default build is unchanged upstream Kata. CI runs the agent's tests with the gate compiled in
(`.github/workflows/yakuza-agent-gate.yaml`, without and with root), as part of the `Yakuza CI` job.

## The two checks of a gated agent

Every `AgentService` request has to pass both.

1. **Its kind.** The agent asks `verdictd`, which answers from its policy of method numbers.
2. **What it asks for.** The gated build turns on the agent's policy engine (`agent-policy`), which
   judges the request's contents against the Rego policy in the guest image,
   `/etc/kata-opa/default-policy.rego`. Without that file the agent does not start.

The host sets the guest's kernel parameters, supplies its init data and sends its requests, so none
of them may get around the two checks: a gated agent has no debug console (that is a shell for the
host), ignores `agent.policy_file`, does not start on init data that carries a policy, and refuses
`SetPolicy` whatever either policy says.

The second check is as strict as its policy. A gated image gets `policy/agent-policy.rego` (below);
an image built by hand with `src/kata-opa/allow-all.rego` lets any contents through.

## The server and its channel

```sh
verdictd <policy-file> <ledger-file>
```

The agent starts it from `/usr/bin/yakuza-verdictd` with the policy `/etc/yakuza/policy` and the
ledger `/run/yakuza/ledger`, and gives it one end of a socket pair as its standard input and output. There is no socket in the file system,
so no other process can connect to it, take its place or answer for it. Without the server
and its policy a gated agent denies everything.

The policy file lists the allowed methods, one decimal number to a line: a method's number is its
position, from 0, among the `rpc` lines of `service AgentService` in
`src/libs/protocols/protos/agent.proto`. Lines may also be empty or start with `#`. The server does
not start on a file it can't read whole.

For each question the client sends four bytes (a sequence byte, the version, 1, then the method's
number, most significant byte first) and reads two: the sequence byte again and the answer. It may
run the request only if the answer is 1. The agent drops the channel on any other reply, on extra
bytes, or when no reply comes in five seconds, and then denies every request until the guest
restarts.

The server writes each answer to the ledger before it sends it, and ends without answering if it
can't, so a request runs only once it is on record (see "The ledger" for the one kind of repeat it
does not write again). It creates the ledger file and never continues
or replaces one.

A process that is already root inside the guest can still tamper with the agent or the server in
memory, or replace the server's binary before the agent starts it. The content check is what stands
between the host and that position, so a policy that allows privileged containers gives it away.

Nothing here holds against a host that boots a different guest or reads this one's memory. That
needs confidential hardware and attestation, which are still to come.

## A gated guest image

```sh
cd tools/osbuilder
sudo -E make USE_DOCKER=true DISTRO=ubuntu YAKUZA_VERDICT=yes \
    YAKUZA_VERDICTD=/path/to/yakuza-verdictd rootfs
```

The image builder installs the server, `policy/methods` as `/etc/yakuza/policy` and
`policy/agent-policy.rego` as the agent's default Rego policy, and builds the agent with the gate. It
refuses an agent that was built without it. `Yakuza CI` publishes the server as the artifact
`yakuza-verdictd-x86_64`; it is static, and needs an x86-64-v3 processor (AVX2) in the guest. The
release packaging under `tools/packaging` does not pass these settings on yet.

The shipped rules are not per-pod rules: any image and command run. A container gets no more of the
guest than an ordinary unprivileged one, so these are refused:

- privileged containers, added capabilities, devices, OCI hooks and CDI devices;
- mounts and storage that reach guest directories or the guest's own disk;
- another container's root or files (what the runtime shares for every container of a pod stays
  shared);
- the guest's own IPC or UTS namespace, so `hostIPC` pods fail, and a root that shares its mounts
  back to the guest;
- exec into a container and writing to its input, so exec probes, `kubectl exec` and `attach` fail;
- loading kernel modules, adding swap, changing firewall rules and reading diagnostics.

Block devices are refused as volumes and as root file systems, so a snapshotter that hands the
guest a disk needs rules of its own. A container's id may not contain `-` (Kubernetes ids don't).
For a stricter or looser image, give the builder your own `AGENT_POLICY_FILE`, and keep
`policy/methods` in step with it.

With a file system shared over virtio-fs, the host controls what is in the shared directory, links
included, and the path rules can't see through them. A gated agent therefore walks each path under
`/run/kata-containers` itself before it mounts from it or onto it, copies to or from it, changes
its owner or mode, or unmounts and removes it: a link anywhere on the way fails the request. What
the host can still do there is change the contents of what it shares.

## The ledger

A record is 43 bytes: its number (8), the SHA-256 digest of the record before it (32, zeros in the
first), the method (2) and the verdict (1), numbers most significant byte first. A checkpoint is a
record count and the digest of the last record.

```sh
ledger_verify <segment-file> <count> <head, 64 hexadecimal digits>
```

It exits 0 if every record follows the one before and the segment ends at the checkpoint, 1 if not
and 2 if it could not check. A changed, dropped, added or reordered record fails.

It reads no further than one record past the checkpoint's count, so making the segment longer
can't keep it from answering.

`verdictd` records the questions it is asked and what it answered. The exception keeps the ledger,
which is in the guest's memory, from growing without end: allowing `ReadStdout`, `ReadStderr`,
`StatsContainer`, `GetMetrics`, `GetOOMEvent` or `GetVolumeStats`, which a client calls over and
over and which only read, is recorded the first time only. Every refusal is recorded. A record says what the check of
the request's kind answered, not what then ran: the content check can still refuse an allowed
request. `SetPolicy`, and any request after the agent has lost the server, is refused without
asking, so it has no record.

After each record the server writes `verdictd: ledger checkpoint <count> <head>` to its standard
error, which is the agent's. The checkpoint has to come from somewhere that the holder of the
segment can't write: whoever can write both can write a new chain that verifies. A line that was
collected outside the guest before the guest was tampered with is such a place against someone who
is root inside the guest, though not against the host that collected it; the ledger file and
anything read back from the guest afterwards are not. Nothing collects those lines yet, and checkpoints
are not signed or written to a chain (see "Anchoring").

## The Expander proof

A proof says that there are records leading from one checkpoint to another, so someone who has the
two checkpoints and the proof can check that without the records.

```sh
toolchain/build-expander.sh /path/to/expander     # needs git, rustup, libopenmpi-dev and AVX2
bazel build //ledger_proof
export LEDGER_PROOF="$PWD/bazel-bin/ledger_proof/ledger_proof"
export EXPANDER_EXEC=/path/to/expander/target/release/expander-exec

ledger_proof/ledger-proof.sh prove  <segment> <from-count> <from-head> <count> <head> <proof>
ledger_proof/ledger-proof.sh verify <proof> <from-count> <from-head> <count> <head>
```

The segment holds just the records between the two checkpoints. It exits 0 if the proof was made
or accepted, 1 if the segment does not hold or the proof is refused and 2 if it could not tell.
`toolchain/test-ledger-proof.sh` proves segments and checks that a changed record, another
checkpoint and a damaged proof are all refused; CI runs it.

[Expander](https://github.com/PolyhedraZK/Expander) is Polyhedra Network's prover (AGPL-3.0). It
runs as a separate program, built from the commit in `toolchain/EXPANDER_COMMIT`; Yakuza contains
none of its code. `ledger_proof` writes Expander's circuit and witness files itself. The circuit
is over GF(2) and one layer deep: every SHA-256 value in between is an input, each tied down by a
constraint of degree two, about 31,000 inputs a record.

What to know before relying on it:

- **Expander's own `verify` is not enough.** It checks a proof against the output the proof claims
  and does not require that output to be zero, so it accepts a proof of a segment that fails.
  `ledger_proof claim` makes that check, and the CI test shows both halves. Verify with
  `ledger-proof.sh`, never with `expander-exec` alone.
- **It reads a setup file from `/tmp`.** Expander loads `/tmp/kzg_srs_<n>.bin` if it exists, and
  whoever writes it chooses what proofs are checked against. The script counts a run only if the
  file was the caller's alone throughout.
- **What a verification trusts** is the two programs, the script and the checkpoints, not the
  segment or the proof. That the circuit says what a ledger is comes from its tests, not from a
  proof about the code. Expander's soundness is its authors' claim; we have not reviewed it.
- **The proof does not save space yet.** It is 1.7 to 3.6 MB, far more than the 43 bytes a record of
  the segments it covers. It is not zero-knowledge either: treat it as revealing the records.
- **Size and cost.** A proof covers 1 to 128 records. At 128, proving took 7 seconds and 4.2 GB of
  memory, and verifying 3 seconds and 2.7 GB, on four cores with AVX-512. Longer stretches are
  proved in pieces: each proof names its two checkpoints, so pieces that meet link up.

## Anchoring

An anchor is a checkpoint written where the ledger's holder can't rewrite it, as one line:
`yakuza-anchor-v1 <ledger-id> <count> <head>`. The id is 32 bytes chosen for each ledger, so that
ledgers don't answer for each other.

```sh
anchor_verify line  <ledger-id> <count> <head>
anchor_verify check <ledger-id> <segment> --solana <file> --icp <file> [--expchain <file>] [--bridge <file>]
```

`check` replays the segment from the start of the ledger and reads each file of anchor lines. It
exits 0 if the files' anchors fit the ledger, 1 if not and 2 if it could not check.

**Fitting is not being anchored.** `anchor_verify` reads no chain, so whoever writes the files
decides the answer: a holder of the ledger can write lines that fit a ledger they rewrote and leave
out the ones that do not. Rely on it against the holder only for files that you read from the
chains yourself, which `anchor_solana/` and `anchor_icp/` do.

- Solana and ICP are both required. Each needs an anchor where the ledger now ends, and one file
  cannot be given for two chains.
- On every chain, every anchor for the ledger has to fit it, earlier ones too. A ledger that was
  written again or cut short after being anchored is refused, even if its new end was anchored.
- EXPchain and the zkBridge copy are witnesses: leaving one out changes nothing, and a conflict
  on one refuses.

A chain's file has to hold every line that the ledger's anchoring key wrote on it and no others.
A line left out can hide a conflict.

### Solana

```sh
anchor_solana/anchor-solana.sh write <rpc-url> <key-file> <ledger-id> <count> <head>
anchor_solana/anchor-solana.sh read  <anchoring-address> <anchors-file> <rpc-url> <rpc-url>...
```

An anchor on Solana is the memo of a transaction signed by the anchoring key. `write` sends one,
with the Solana command line and the key file that it is given, and waits for it to be final.
`read` goes through every transaction that names the anchoring address. From each it takes the raw
bytes, checks the anchoring key's signature of them itself (`openssl`), and keeps the anchor memos
of those that took effect. It asks two nodes or more and refuses unless all report the same
anchors. It needs curl, jq, openssl 3 and `anchor_verify`, which parses the transactions. Both
directions refuse any chain but devnet, unless `SOLANA_ANCHOR_CHAIN` names a local one, and always
refuse mainnet. CI runs both against a chain on the runner (`toolchain/test-anchor-solana.sh`);
nothing has been sent to devnet yet.

- The key stays on the host, outside every workload, in a file that only its owner can read, and
  signs nothing else. Whoever holds it can anchor a rewritten ledger, but cannot take back the
  earlier anchors, which then conflict.
- A verifier has to know the anchoring address from somewhere the ledger's holder cannot change.
- **No node can make up an anchor,** because the signature is checked here.
- **A node can hide one, or report a failed transaction as good.** That takes every node asked, so
  choose nodes run by different parties, none by the ledger's holder. The script cannot tell that
  two addresses are one party's.
- Public nodes drop old transactions in time, and devnet can be reset. A read then fails if one
  node still has an anchor, and misses it if none does. An anchor on devnet is evidence for
  testing, not a lasting record.

### Internet Computer

```sh
anchor_icp/anchor-icp.sh write <url> <root-key> <canister> <module-sha256> <identity> <ledger-id> <count> <head>
anchor_icp/anchor-icp.sh read  <url> <root-key> <canister> <module-sha256> <anchors-file>
```

An anchor on ICP is a line in an anchor canister (`anchor_icp/canister/`): a list that the one
identity named at install adds to and anyone reads, with no way to change or remove a line. It is
ordinary Rust, since the Rattle compiler does not target WebAssembly. Both of its methods are
update calls, so the subnet signs every answer, and `read` checks the signature against the
network's root key. `write` and `read` both refuse a canister that has a controller or runs other
code than the hash given, because a controller could reinstall it and start the list again. They need the
`icp` command line and jq. CI runs both against a local network (`toolchain/test-anchor-icp.sh`);
no canister has been deployed publicly.

To deploy one, which spends cycles:

```sh
cd anchor_icp/canister
cargo build --locked --release --target wasm32-unknown-unknown
icp canister create --detached --network ic
icp canister install <canister> --network ic \
  --wasm target/wasm32-unknown-unknown/release/yakuza_anchor_canister.wasm \
  --args '(principal "<anchoring-identity-principal>", false)'  # true for a list of statements
icp canister settings update <canister> --remove-controller <your-principal> --network ic
```

- Anchors are written only after the last command. It cannot be undone: after it nobody can change or delete the canister through its
  settings. Keep the wasm you deployed, since readers need its SHA-256.
- The canister pays for every call, and anyone can read it, so keep it topped up with cycles
  (anyone can top it up). One that runs out is in time removed with its list, and reads then fail.
- A reader must get the canister id, the module hash and the root key from somewhere the ledger's
  holder cannot change. `read` trusts the subnet that runs the canister and the network's
  governance, which can change any canister. No single node or gateway can forge an answer.

### EXPchain and zkBridge

```sh
anchor_evm/anchor-evm.sh write <rpc-url> <keystore> <password-file> <contract> <code-sha256> <ledger-id> <count> <head>
anchor_evm/anchor-evm.sh relay <rpc-url> <keystore> <password-file> <contract> <code-sha256> <copy-chain> <witness> <ledger-id> <count> <head>
anchor_evm/anchor-evm.sh read      <contract> <code-sha256> <writer> <anchors-file> <rpc-url> <rpc-url>...
anchor_evm/anchor-evm.sh read-copy <copy-chain> <witness> <code-sha256> <contract> <anchors-file> <rpc-url> <rpc-url>...
anchor_evm/anchor-evm.sh hash <artifact>
```

These are witnesses beside the two required chains. `YakuzaAnchor` (`anchor_evm/src/`) on EXPchain
testnet keeps the lines that one writer adds; `relay` has it send one of them through zkBridge to a
`YakuzaWitness` on Sepolia or BSC testnet (`<copy-chain>` is `sepolia` or `bsc-testnet`), which
takes a line only from zkBridge and only as sent by that contract. Both take only lines of the one
kind they were deployed for, anchors or statements. Neither has an owner, an upgrade or a way to remove a line. `read`'s file goes to `anchor_verify check --expchain` and
`read-copy`'s to `--bridge`; leaving either out changes nothing, and a conflict on either refuses.
The script needs Foundry's `cast`, jq and, to write, `anchor_verify`. CI installs the Foundry that
`anchor_evm/tools/package-lock.json` pins by hash, and runs the script against chains
on the runner with a stand-in for zkBridge (`toolchain/test-anchor-evm.sh`). **Nothing has been
deployed or sent to any testnet, so neither EXPchain nor the real zkBridge has been tried.**

To deploy, which spends testnet gas that the owner claims from the faucet:

```sh
cd anchor_evm
cast wallet new ~/.yakuza anchoring  # an encrypted key, kept outside the repository
# Put its password in ~/.yakuza/password, then: chmod 600 ~/.yakuza/anchoring ~/.yakuza/password
bridge=0xa8a4547Be2eCe6Dde2Dd91b4A5adFe4A043b21C7     # zkBridge, on all three testnets
forge create src/YakuzaAnchor.sol:YakuzaAnchor --broadcast --rpc-url <expchain> \
  --keystore ~/.yakuza/anchoring --password-file ~/.yakuza/password --constructor-args <writer> $bridge false
forge create src/YakuzaWitness.sol:YakuzaWitness --broadcast --rpc-url <sepolia> \
  --keystore ~/.yakuza/anchoring --password-file ~/.yakuza/password --constructor-args $bridge 131 <anchor-contract> false
./anchor-evm.sh hash out/YakuzaAnchor.sol/YakuzaAnchor.json     # <code-sha256> for write and read
./anchor-evm.sh hash out/YakuzaWitness.sol/YakuzaWitness.json   # and for read-copy
```

The last constructor argument says what the list holds: `false` for anchors, `true` for statements
(see Admission). A contract takes no other kind. The chain ids in the constructor and in zkBridge's calls are zkBridge's own (EXPchain testnet 131,
Sepolia 119, BSC testnet 103). Polyhedra's [RPC](https://docs.polyhedra.network/expchain/rpc),
[faucet](https://docs.polyhedra.network/expchain/faucet) and
[zkBridge](https://docs.polyhedra.network/expchain/zkbridge) pages give the endpoints.

- A reader gets the addresses, the writer and the code hashes from somewhere the ledger's holder
  cannot change. The code hash is that of the source here, so build it yourself.
- An answer from an EVM node carries no proof, so two nodes or more must agree. One honest node is
  enough to stop another from hiding or adding a line. The script refuses the same host twice and
  URLs that hide their host, and cannot tell that two hosts are one server: take the addresses from
  nobody who holds the ledger.
- zkBridge is a hosted service behind a contract that its operator can upgrade. It could deliver
  late, not at all, or something that was never sent. That is why its copy is only a witness. A
  false line in the copy makes `check --bridge` refuse the ledger for as long as it is given: the
  file from `read` shows whether the line was ever written on EXPchain.
- A testnet can be reset, so these anchors are evidence for testing, not a lasting record.

On local networks every chain of roadmap Phase 9 is now written and read. On public ones nothing is
anchored until the owner deploys and sends.

## Admission

The owner says what may run, and can take that back, with statements written on the chains. Each is
one line:

```text
yakuza-grant-v1 <authority> <deploy>
yakuza-revoke-v1 <authority> <deploy>
```

Both ids are 32 bytes in hexadecimal. The authority is a name the owner chooses, and the deploy is
a digest of what would run.

```sh
admission_verify line  grant|revoke <authority> <deploy>
admission_verify check <authority> <deploy> --solana <file> --icp <file> [--expchain <file>] [--bridge <file>]
                       [--max-age <seconds>]
```

`check` exits 0 if the files admit the deploy, 1 if not and 2 if it could not check. With
`--max-age`, a file written longer ago, or dated in the future, is one it could not check.

- Solana and ICP both have to grant. An owner who cannot write to one of them cannot admit anything.
- A revocation on any chain given, EXPchain and zkBridge included, refuses the deploy.
- A revocation is final: the order of lines is ignored, so a later or replayed grant does not undo
  it. To admit the same thing again the owner uses a new authority.
- A witness only takes away. It never stands in for a missing grant.

`admission_verify` reads no chain, so whoever writes the files decides the answer: a host has to
read the chains itself, with the scripts below.

### Writing and reading statements

The three anchor scripts carry statements when given `--statements` first. `write` then takes
`grant|revoke <authority> <deploy>` where it takes a ledger id, a count and a head, and `read`
writes the file that `check` takes. Set `ADMISSION_VERIFY` to the `admission_verify` binary.

```sh
# On the owner's own machine, with the owner's key.
anchor_solana/anchor-solana.sh --statements write <rpc-url> <owner-key-file> grant|revoke <authority> <deploy>
anchor_icp/anchor-icp.sh --statements write <url> <root-key> <canister> <module-sha256> <owner-identity> grant|revoke <authority> <deploy>
anchor_evm/anchor-evm.sh --statements write <rpc-url> <owner-keystore> <password-file> <contract> <code-sha256> grant|revoke <authority> <deploy>

# On a host, which holds no key.
anchor_solana/anchor-solana.sh --statements read <owner-address> <solana-file> <rpc-url> <rpc-url>...
anchor_icp/anchor-icp.sh --statements read <url> <root-key> <canister> <module-sha256> <icp-file>
anchor_evm/anchor-evm.sh --statements read <contract> <code-sha256> <owner-address> <expchain-file> <rpc-url> <rpc-url>...
```

`anchor-evm.sh --statements relay` and `read-copy` send a statement through zkBridge and read the
copy, as they do for anchors.

- **The owner's key never goes to a host that runs sandboxes** (W3-06), and it is not the anchoring
  key, which does. Whoever holds it can admit anything.
- Statements need a canister and contracts of their own, deployed as above with the owner as the
  writer and `true` for statements. A list takes one kind of line, so the anchoring key, which is on
  a host, cannot put a grant where a host reads.
- On Solana the address of the owner's key is what a host is told to read. `read` refuses a key that
  has signed an anchor, since such a key has been on a host. Use a new key for the owner and never
  anything else.
- A host has to get the address, the canister, the contracts and the code hashes from somewhere a
  workload cannot change.
- `read` fails, and leaves the file as it was, if nodes disagree or a statement cannot be read. A
  file it writes is dated when the read began, so `--max-age` bounds how old what it holds may be.
- The canister counts grants and revocations apart, 100,000 of each, so a full list of grants can
  still be revoked, every one.

CI writes, reads and checks statements on local chains. **Nothing has been sent to a public
network:** that needs the owner's yes.

### The gate on the host

A shim built with `make -C src/runtime-rs YAKUZA_ADMISSION=yes` (cargo feature
`yakuza-admission`) starts a sandbox only while the statements admit it. The default build is
unchanged upstream Kata. It has been tested with the real checker and no virtual machine: **no
sandbox has been blocked or stopped on a real host yet.**

A pod says what it would run in the annotation `io.katacontainers.yakuza.deploy`, which the
runtime's `pod_annotations` in containerd's configuration must include:

```yaml
metadata:
  annotations:
    io.katacontainers.yakuza.deploy: |
      yakuza-deploy-v1
      docker.io/library/nginx@sha256:<64 hexadecimal digits>
```

Each image is written exactly as the pod's containers name it, and pinned by its digest. The deploy
is the SHA-256 of these lines, each ended by one newline:

```sh
sha256sum deploy.txt                                # <deploy>
admission_verify line grant <authority> <deploy>    # what `write` writes
```

The host needs, all belonging to root and out of reach of any workload. The gate refuses if one of
these, or any directory above it, belongs to someone else or can be written by its group or by
others, or if any part of its path is a link. So the reads run as root too:

| Path | Holds |
|---|---|
| `/usr/libexec/yakuza/admission_verify` | The checker |
| `/etc/yakuza/admission/authority` | The authority whose statements count |
| `/etc/yakuza/admission/witnesses` | Optional: the witnesses that have to answer, `expchain` or `bridge`, one to a line |
| `/var/lib/yakuza/admission/solana`, `icp` | The files that `--statements read` writes |
| `/var/lib/yakuza/admission/expchain`, `bridge` | The same, only where a witness is read. A named witness without its file refuses |

Run the reads on a timer, for example every minute, each with its file above as the one to write.

- A sandbox is refused before anything is made for it, and each container before it is created. A
  container has to run an image that the manifest names, apart from the sandbox's own container,
  whose image containerd chooses. A caller that does not set containerd's CRI annotations, such as
  `ctr`, is refused.
- Every 10 seconds a running sandbox is checked again, and stopped once it is not admitted. A file
  older than 300 seconds counts for nothing, so a sandbox is stopped within about 5 minutes and 20
  seconds of a revocation becoming final, plus the time the virtual machine takes to stop. This
  assumes that the chains' nodes report the revocation.
- **If the reads stop working for 5 minutes, every sandbox on the host is stopped** and none
  starts. That is the price of the bound above.
- A grant covers images, not what a pod does with them: its commands, environment and mounted
  files are the pod's own. Whoever can create pods can run an admitted image with other commands.
- The gate trusts the kubelet and containerd to run the image they say they do. It reads the image
  from the annotation that containerd sets, so whoever can call containerd or the shim directly can
  name one image and run another: keep those sockets to root. It covers Kata sandboxes only: the
  cluster has to stop pods choosing another runtime.
- Whoever can write the files above decides what is admitted, and can keep an old grant looking
  fresh.
- A changed shim can skip all of this. A guest built to check for itself, below, narrows that.

### The gate in the guest

A guest image built with `YAKUZA_ADMISSION=yes` and `YAKUZA_VERDICT=yes` (cargo feature
`yakuza-admission` of the agent) creates a container only for a deploy that the owner signed. The
guest cannot reach a chain, so the owner signs each deploy once more, for the guest. It has been
tested without a virtual machine: **no container has been refused inside a real guest yet.**

The image holds one line, `<authority> <public key>`, in `/etc/yakuza/admission/owner`, given to
the image builder as `YAKUZA_OWNER`. The key is the owner's, the one that the Solana statements are
signed with, and signing happens on the owner's machine:

```sh
guest_grant/guest-grant.sh public <keypair-file>                        # <public key>
guest_grant/guest-grant.sh sign <keypair-file> <authority> <deploy>     # <signature>
```

The pod carries the signature beside its manifest:

```yaml
metadata:
  annotations:
    io.katacontainers.yakuza.guest-grant: <signature, 128 hexadecimal digits>
```

- The agent refuses every container, the sandbox's own included, unless the pod has the manifest
  and the owner's signature of it. A container other than the sandbox's own has to run an image
  that the manifest names. One guest runs one deploy.
- Without a good owner file the agent creates no container.
- **The guest does not learn of a revocation.** A signature does not expire, and the guest's clock
  is the host's to set, so a changed shim can use a signature again after the deploy is revoked.
  Stopping a revoked deploy stays with the gate on the host.
- **The guest cannot see what an image holds.** It reads the image's name from the annotation that
  the runtime passes on, so a changed shim can name one image and supply other files.
- Only the signature is checked, not the statements on the chains.
- All of this holds only where the guest that boots is the gated image. Nothing yet proves that to
  the owner: that needs attestation on TEE hardware.

## What is proved

`verdict/specs/Lib.antt` and the contracts in `verdict/src/lib.rt` are the claim: `decide` returns
`Allow` only for a well-formed version 1 frame that names one of the agent's methods and that the
policy lists, never panics, and terminates. An empty policy denies everything. `policy` reads the
file exactly as the specification says, and `answer` replies 1 only to `Allow`.

`verdictd/` is not proved: it is the I/O around those functions, written in Rattle's Rust dialect,
and only its tests say what it does.

`ledger/` is proved only never to panic and to terminate. That `replay` accepts exactly the chains
described above, and that its digest is SHA-256, is what its tests say, not what a proof says.
`ledger_verify/` is I/O in the Rust dialect, with tests only.

`anchor/` is proved never to panic and to terminate, and `anchored` to compute the rule in
`anchor/specs/Lib.antt`: both required chains match and no witness conflicts. How `seen` reads a
chain's anchors against the ledger is what the tests say. `anchor_verify/` is I/O in the Rust
dialect, with tests only, as is `solana_memo/`, the parser of Solana transactions. `anchor_solana/` is a shell
script with tests only, as is `anchor_icp/`, whose canister is ordinary Rust with unit tests.
`anchor_evm/` is Solidity and a shell script with tests only.

`admission/` is proved never to panic and to terminate, and `says` and `admitted` to compute the
rules in `admission/specs/Lib.antt`: any revocation wins, both required chains have to grant, and a
witness can only refuse. `admission_verify/` and `chainfile/` are I/O in the Rust dialect, with
tests only.

This is a library proof. It becomes a claim about an executable only when a binary that uses it gets
a verdict, and it does not cover how a caller reads the frame or acts on the answer.

## Build

```sh
toolchain/fetch-rattle.sh          # the pinned Rattle source, into .rattle
bazel build //...   # builds and checks every proof
bazel test //...
toolchain/check-methods.sh         # the method count still matches agent.proto
```

CI runs the same build, proofs and tests on the self-hosted pool, whose image holds the compiler.
A pull request from a fork never runs there, so `Yakuza CI` refuses a fork that changes `src/yakuza` or
`agent.proto`; a maintainer brings such a change in on a branch of this repository.

With a compiler already on the host, `toolchain/use-rattle.sh /path/to/rattle` writes `local/` and
`user.bazelrc`; pass the latter with `--bazelrc="$PWD/user.bazelrc"`.

The compiler and what it builds need an x86-64-v3 processor (AVX2). On a host without it, put a
`user.bazelrc` here that points `--@rattle//bazel:rattle` at a wrapper running a compiler of the same
commit under `qemu-x86_64 -cpu max`, pass it explicitly with `--bazelrc="$PWD/user.bazelrc"` on
direct `bazel` invocations (`toolchain/test-under-qemu.sh` passes it itself when present), and run
the tests with `toolchain/test-under-qemu.sh verdict verdict_test` (and the same for `verdictd`).
`.bazelrc` deliberately does not auto-import it and it is deliberately not gitignored: an
auto-loaded, invisible rc file planted by an extracted archive would otherwise redirect the
compiler on the next `bazel` run, exactly as a planted `.rattle` could.
