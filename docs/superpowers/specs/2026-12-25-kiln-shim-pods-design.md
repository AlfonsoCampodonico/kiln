# kiln-shim: whole pods — Implementation Design

**Date:** 2026-12-25
**Status:** Implemented.
**Implements:** sidecars and pods of several containers, CSI and other mounted volumes, `subPath`, stats, `OOMKilled` and in-place resize: what [kubernetes.md](../../kubernetes.md) listed as "not yet".
**Changes:** the [v1 design](2026-10-21-kiln-shim-v1-design.md)'s one VM per container, one container at a time; and the [exec and volumes design](2026-10-30-kiln-shim-exec-volumes-design.md)'s pod disk and refused volumes. §8 lists the changes.

---

## 1. One VM per pod

A pod's containers share `localhost`, IPC and, when asked, PIDs. With a VM per container, none of that works without rebuilding it over vsock. So a pod is one VM, and a container is a set of namespaces in it: PID, mount and cgroup of its own, network, IPC and UTS shared.

The boundary moves with it. Between pods, and between a pod and the node, it is still the VM. Between a pod's containers it is now what it is with runc: namespaces, capabilities and cgroups. Kubernetes promises no more than that inside a pod.

| Option | Why not |
|---|---|
| A VM per container, joined | `localhost`, shared `emptyDir` and `/dev/shm` would each need their own channel, and every sidecar would cost a guest kernel. |
| All containers in one VM, no cgroups | One container's leak would take the pod down, and `OOMKilled` could not name the container. |

The VM boots at the first container's `Create` and ends with the pod. If the VM dies, every container in it exits, and the next `Create` boots a new one on the same scratch disk, so `emptyDir` survives a restart.

A container whose process does not die within 10 seconds of SIGKILL takes the VM with it: containerd must be able to rely on the kill.

## 2. Protocol 5: pod mode

`Mode::Pod` boots a VM without a workload. The host then starts containers over the connection that `exec` already uses:

- `ContainerStart` starts one: its process, privileges (capabilities, `no_new_privs`, groups, read-only root and masked paths), layers, volumes, limits. `ExecStart` names the container it joins.
- `ContainerUpdate` changes limits, and `ContainerUpdated` answers.
- `StatsRequest` asks, and `Stats` answers.
- `ExecExited` says whether the kernel killed the container for its memory.

A guest that answers what it was not asked, or that sends any of these outside pod mode, breaks the protocol and is killed, as before. `kiln run` and build mode are unchanged.

## 3. Root filesystems

Firecracker has room for 17 devices and cannot take new disks while it runs, and a container's image is known only when it starts. So:

- The first container's erofs layers are disks, as in v1. A pod with one container is as fast as before.
- Later containers' layers are files, served over vsock (§4) and mounted by the guest's erofs from a file. The guest caches the pages, so what a container reads is read once.
- Each container's writable layer is a directory on the pod's one scratch disk (`scratch_disk` + `pod_disk`).

## 4. The file server

CSI drivers and kubelet mount volumes on the node. Sharing a mounted directory with a VM needs a filesystem protocol; the choices were:

| Option | Why not |
|---|---|
| virtio-fs | Firecracker doesn't have it. |
| 9p over vsock | Slower, weaker POSIX semantics, and not in the guest kernel's config. |
| NFS over vsock | Needs a server on every node, and its vsock transport is not upstream. |
| **FUSE over vsock** | The guest kernel's own FUSE client, with a small relay in `kiln-init`; the server is ours (`kiln-share`). |

`kiln-share` runs as a process of its own per VM, started by the shim, since only root can act as the users in the pod:

- It gets open directories and files from the shim, and nothing else. It lives in an empty mount namespace, without a network and without the capabilities it doesn't need.
- The guest is hostile. Every name is one component, opened without following links from a directory already in the share. Only regular files are opened. Device nodes and sockets are never opened on the host.
- Each request is done with the user and group the guest names. Root in the guest is root on the volume, as with runc.
- A read-only volume is read-only in the server, not only in the guest.

What it costs is in kubernetes.md: locks are the guest's own, no ACLs, no mounts that appear later.

## 5. What the shim accepts

- kubelet's volume directories: every `kubernetes.io~<plugin>` under the pod's own `volumes/`, its `volume-subpaths/`, its `etc-hosts` and its termination message files. The path must belong to the pod by its UID.
- A `subPath` must be a bind mount that `/proc/self/mountinfo` says comes from one of the pod's own volumes. kubelet makes it that way against link swaps, and the shim checks it rather than trusts the path.
- hostPath stays refused. It is the node's own filesystem, and a RuntimeClass that isolates pods should not hand it out by default.

## 6. Resources

- A container's limits become its cgroup's in the guest: `memory.max`, `cpu.max`, `cpu.weight`, `pids.max`.
- The VM boots with the sum of the limits (or `default_memory_mib` for the containers without), plus 64 MiB for the guest's kernel, and has a virtio-mem device up to `max_memory_mib`. Both VMMs have one.
- When a container starts or `Update` raises a limit, the shim plugs memory in first and sets the cgroup after. When a limit falls, the cgroup goes first. The guest gives back what it can free, and the shim doesn't wait for it.
- Plugged memory comes online as movable, so it can leave again.
- The VM has `max_cpus` vCPUs, of which the kernel starts the ones needed (`maxcpus=`) and `kiln-init` brings the others online. An offline vCPU is a halted thread.
- What doesn't fit under `max_memory_mib` fails `Create` or `Update` with that name, so kubelet reports a resize that failed and the container runs on.

## 7. Stats and OOM

- `Stats` returns containerd's `io.containerd.cgroups.v2.Metrics`, filled in from the guest's cgroup files.
- `kiln-init` watches each container's `memory.events`. A kill becomes `TaskOOM`, sent before `TaskExit`, which is what makes CRI report `OOMKilled`.
- The guest reports its own numbers. A hostile guest can lie about its containers, not about the pod: the VM's processes are in the pod's cgroup on the node, which kubelet reads itself.

## 8. What changed for users

- Init containers run in the pod's VM, no longer one VM each: the pod boots once, and `emptyDir` with `medium: Memory` is now shared.
- `scratch_disk` is the pod's and not each container's.
- A command that doesn't exist now fails `Start`, as with runc, rather than exiting 127.
- The RuntimeClass overhead should be 130Mi: the guest's kernel, the VMM, the VM's worker and the file server.

## 9. Tests

| What | Where |
|---|---|
| Protocol, sizing, mounts, the pod's state machine with a fake worker | `cargo test` |
| The server under a real FUSE mount; containers without a VM | `cargo test -p kiln-share`, `-p kiln-init` as root |
| A pod on Firecracker and Cloud Hypervisor: sidecar, layers from the server, a host directory, OOM, stats, memory and CPU growth | `crates/kiln-run/tests/pod.rs` |
| containerd, CRI and CNI, on both VMMs | `scripts/shim-e2e.sh`, the `shim-x86_64` CI job |

## 10. Left out

- `sizeLimit` of an `emptyDir`, hostPath, raw block volumes, devices, `hostNetwork`, IPv6 in the guest.
- Locks shared with other pods. FUSE can forward them; the server would have to hold them per guest process.
- Taking disks for later containers' layers when the VMM can (Cloud Hypervisor hot-plugs disks): faster, but a second path to test.
