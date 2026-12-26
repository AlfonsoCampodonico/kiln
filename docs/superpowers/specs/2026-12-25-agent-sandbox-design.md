# The agent sandbox — Design

**Date:** 2026-12-25
**Status:** Rev 1.1, implemented
**Scope:** snapshot, restore and fork of guests started by `kiln run` (roadmap codename **sagger**), and the commands a sandbox needs to be driven from outside: a detached run, `exec`, `logs`, `stop`, `ps`.
**Related:** `2026-09-30-kiln-design.md` (§3 threat model, §9 runtime, §9.8 one protocol), `2026-10-21-lazy-restore-design.md` (the bundle, the snapshot artifact, lazy restore), `../../format.md` (normative for the protocol and the sidecar).

---

## 1. Goals and scope

An agent gets a VM to work in. It installs things, runs commands, and reaches a state worth keeping. From there it wants to go back to that state, or to try several things at once from it.

1. **Snapshot** a running `kiln run` guest: its processes, memory and disk.
2. **Restore** it, now or later, here or (through a registry) on another host with the same VMM and CPU.
3. **Fork** it: N copies of a running guest, each going its own way, while the original keeps running.
4. **Drive** it: start in the background, run commands in it, read its output, stop it.

```
kiln run -d --name dev IMAGE
kiln exec dev -- make deps
kiln fork dev -n 3                    # three copies, dev keeps running
kiln snapshot create dev ./ready      # a bundle directory
kiln restore ./ready --name again
```

### Non-goals

- A daemon. Every sandbox is one `kiln` process that owns its VM, as `kiln run` is now.
- Snapshots of guests with `-i`, `-t`, `--persist` or a build, or of Kubernetes pods (§3.5).
- Moving a snapshot between VMMs, VMM versions, architectures or CPU models. vmkit refuses it.
- Diff snapshots. Chunks already dedup across full ones.
- An SDK. The control socket (§6) is private to one version of `kiln`.

---

## 2. What was in the way

A restored VM gets new sockets. The guest's vsock connections do not survive, and `kiln-init` ends the VM when its control connection closes. The two VMMs also differ:

| | Firecracker | Cloud Hypervisor |
|---|---|---|
| Guest connections of the **source** VM | reset when the snapshot is created | keep working |
| Guest connections of a **restored** VM | already reset in its memory | left open but dead: no reset ever arrives |

So `kiln-init` cannot wait for a reset to learn that it was restored. The rest of the state is easier, because the guest's memory holds it: mounts, processes, the network configuration (the same addresses in every sandbox).

**Decision: the guest closes its connections first.** The host asks, the guest closes everything and says so, and only then is the snapshot taken. Then nothing in the snapshot depends on a connection. The source, a restore and a fork all resume the same way: the guest connects again. Neither VMM's behaviour on open connections matters.

Rejected:
- **Detecting the restore** (VMGenID, a clock jump): not on both VMMs and both architectures, and the source would need a second path.
- **Keeping the connections** by replaying vsock state: neither VMM exposes it.

---

## 3. Suspend and resume

The control protocol gains four messages, all normative in `docs/format.md`:

| Message | Direction | Meaning |
|---|---|---|
| `Suspend` | host → guest | Close every connection. A snapshot may follow. |
| `Suspended` | guest → host | Last message on this connection; the outputs are parked. |
| `Reconnect` | guest → host | First message on a new control connection. |
| `Resume` | host → guest | Answers `Reconnect`: the hostname, the time and fresh entropy. |

`Running` then means the guest is running again, as it does after a boot.

### 3.1 The sequence

1. The host checks that the guest can be suspended (§3.5), and holds new execs back.
2. The host stops listening, so that a new connection from the guest is refused, and sends `Suspend`.
3. `kiln-init` parks its output relays: each keeps what it has read and not yet sent, stops reading, and closes its connection. It sends `Suspended` and closes the control connection.
4. The host reads its streams to EOF. All output up to that point is in, and nothing is in flight.
5. The snapshot is taken. The VM is paused only for this step.
6. The VM resumes. `kiln-init` has been trying to connect since step 3. The host listens again, the guest connects and sends `Reconnect`, and the host answers `Resume`.
7. `kiln-init` applies `Resume` (§3.3), sends `Running`, and connects its output streams again.

The guest's processes run throughout, apart from the pause. One that writes much output blocks on a full pipe between steps 3 and 7, and loses nothing.

A restored or forked VM starts in the middle of step 6. The host that started it does the same as the source's host.

### 3.2 Connecting again

`kiln-init` may be frozen at any instruction between steps 3 and 7, and wakes up on another host. So its connecting loop assumes nothing: a connect or a read that fails or times out closes the socket and starts over, without a limit. An attempt that got no `Resume` within 5 s is dropped. The host accepts several control connections before `Running` for that reason, one at a time, the newest winning, and gives up after the boot timeout.

Giving up kills the VM. So does a guest that does not answer `Suspend`: after 10 s the snapshot fails, but the guest may still close its connections later, and the host then lets it connect again. A snapshot that fails for any other reason leaves the run as it was.

### 3.3 What a restored guest must not share

Two guests from one snapshot are the same machine twice. `Resume` separates what the kernel and `kiln-init` can:

- **Entropy.** 64 fresh random bytes, mixed into the kernel's pool, followed by a reseed. Without it, both kernels could hand out the same random numbers.
- **Clock.** The guest's wall clock stopped at the snapshot. It is set from the host's.
- **Hostname.** The new run's, also in `/etc/hostname` and `/etc/hosts`, unless the guest has changed those files.

**What stays shared, and is documented:** random state inside a process (a seeded PRNG, a TLS library's pool, an ASLR layout), keys and tokens the guest already holds, and anything it was in the middle of on the network. A remote server sees an open TCP connection from both copies vanish.

### 3.4 Network

The guest's addresses are the same in every sandbox, so its configuration is right as it is. vmkit gives the tap a fixed MAC address, so its neighbour entry for the gateway is right too. Open connections time out or are reset; new ones work at once.

### 3.5 What can be suspended

The host refuses, with a message that names the reason:

- a guest with `-i` or `-t`: its stdin is a stream the host cannot replay to a copy;
- a guest with a `--persist` disk: a copy would hold an old view of a disk that has moved on;
- a guest while an `exec` runs: wait for it or end it;
- a guest that is not running yet, or is stopping;
- a guest whose `kiln-init` is older than this protocol: convert the image again, or pass `--init`.

---

## 4. The bundle

A sandbox snapshot is a vmkit bundle (`bundle.json`, state, memory, the captured scratch disk) and one more file, **`kiln.json`**: what the host needs to run the guest again.

- the version of this file, and the guest's protocol version;
- the image's reference and manifest digest, and the architecture;
- the digests of the init layer and the app layers, in disk order;
- the config the guest was started with;
- the network policy the guest had, for information.

**Read-only disks are not captured.** They are the image's layers, already in the store under their digests, and shared by every copy. A restore needs them there, and otherwise says which image to pull. An init layer built from `--init` is added to the store for the same reason, but nothing tags it: after a `kiln gc` such a snapshot cannot be restored.

**The artifact format does not change.** `kiln.json` is a file of the bundle directory, so `kiln snapshot push` and `pull` carry it as they carry the others. A lazy pull fetches it eagerly, since the host reads it before the VM starts. A lazily pulled directory whose chunks are not all in the store is refused, with the hint to restore by name.

**A snapshot holds secrets**: all of the guest's memory, its environment and its disk. Bundles are created 0700. `kiln snapshot create` says so when it is done, and the documentation says it before `push`.

---

## 5. Fork

`kiln fork RUN -n N`: suspend, snapshot into a temporary bundle, resume the source, restore N times, delete the bundle.

- **Memory is shared** on Firecracker, which maps the bundle's memory file copy-on-write. Copies of an idle guest cost only the pages they touch. The mapping outlives the file's name, so the bundle can be deleted once every copy runs. Cloud Hypervisor reads the memory in full.
- **The scratch disk is copied**, as a reflink where the filesystem can (XFS, btrfs), else sparsely.
- **The bundle goes on disk**, next to the runs' scratch disks in `$KILN_HOME/scratch`, never in the run directory: that is a tmpfs, whose pages count against the VM's own memory limit.
- **Each copy is a detached run** of its own, with its own `kiln` process, run directory and network namespace. It outlives the source.
- **Its network policy is the source's**, passed on explicitly. Published ports are not inherited, as two VMs cannot share a host port; `-p` publishes new ones when N is 1.
- **Names:** one copy is `NAME`, more are `NAME-1` to `NAME-N`. N is at most 64.
- **All or nothing.** If a copy does not come up, the others are stopped and the command fails. The source runs on in either case.

---

## 6. Driving a sandbox

### 6.1 Detached runs

`kiln run -d` starts another `kiln` process in its own session and waits until the guest runs, then prints the run's name. A failure before that is reported as it is without `-d`, with the same exit code. The process then owns the VM, and ends with it. Its messages go to `kiln.log` and the guest's output to `output.log`, both in the run directory. `output.log` keeps the last 16 MiB; `kiln.log` holds only kiln's own few messages and is not capped.

`--name` names a run. Names are unique among live runs of this user on this host. Every command takes a name, a run id, or a prefix of an id that only one run has.

A finished detached run leaves nothing behind, as with `docker run --rm`. `kiln logs -f` and `kiln wait`-like use is served by not detaching.

### 6.2 The control socket

Every run, detached or not, listens on `<run_dir>/kiln.sock`.

- **Access:** the run directory is 0700, and the socket is not in the part of it that the VMM sees.
- **Requests** are one JSON line each, answered with JSON lines. An `exec`'s stdin, stdout and stderr are passed as descriptors, so no bytes pass through the owner's protocol.
- **It is private** to one version of kiln: a client of another version is refused, with both versions named.
- **Requests that suspend are serialised.** A second snapshot waits for the first.
- A client that disconnects ends its exec with SIGHUP, as closing a terminal does.

### 6.3 Commands

| Command | |
|---|---|
| `kiln run -d [--name NAME] IMAGE [CMD...]` | Start in the background; prints the name. |
| `kiln ps [--json]` | Live runs: name, image, age, state. |
| `kiln exec [-i] [-t] [-e K=V] [-w DIR] [-u USER] RUN CMD...` | Run a command in the guest; exits with its code, or 125 when it could not be started. |
| `kiln logs [-f] RUN` | The main process's output. |
| `kiln stop [--time SECS] RUN` | As SIGTERM to its `kiln run`, then wait. `--time` kills it after that time; by default the run's own stop timeout holds. |
| `kiln snapshot create [--stop] RUN DIR` | Write a bundle. `--stop` ends the source instead of resuming it. |
| `kiln restore [-d] [--name NAME] [-p ...] [--egress ...] SNAPSHOT` | A bundle directory, or a snapshot in the store (`kiln snapshot pull`). |
| `kiln fork [-n N] [--name NAME] [-p ...] RUN` | Copies; prints their names. |

`kiln restore` takes its network policy from the command line and the default is `restricted`, never what the bundle says: a bundle can come from someone else. When the source's policy was different, it says so.

---

## 7. Security

- **T1. The guest stays untrusted in the new states.** `Suspended`, `Reconnect` and `Running` are accepted only where the sequence allows them. The number of connections and the time are bounded.
- **T2. A bundle is untrusted.** `kiln.json` is size-limited and strictly parsed, its config is validated as a fresh one is, and its digests name blobs that the store has verified. It can never widen the network policy or name a host path.
- **T3. The control socket gives control of the VM and nothing else.** Requests name no host path except a snapshot's destination, which the client's own user could write anyway.
- **T4. The VMM writes the memory file** to a directory it can write. vmkit moves that out of its reach before reading it (lazy-restore design §4).

---

## 8. Testing

- **Without a VM:** the protocol's sequence and encodings; the session against a scripted guest over Unix sockets: a snapshot in the middle of output, late and repeated connections, a guest that does not answer, a failed snapshot; `kiln.json` round trips and refusals; the control socket.
- **On KVM, both VMMs:** a guest writes continuous numbered output across a snapshot, and the source and the restored copy both continue it without a gap; the hostname, clock and `/dev/urandom` of two copies differ from each other's as they should; the network works after a restore; the CLI end to end, including `fork -n 2`, `exec` in the copies, and a lazy pull.

arm64 is tested by hand under Lima, on Firecracker, as the rest of kiln is.
