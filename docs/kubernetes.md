# Running pods: the containerd shim

`containerd-shim-kiln-v1` is a containerd shim v2 (runtime type `io.containerd.kiln.v1`). Behind a Kubernetes RuntimeClass `kiln`, it runs a pod as one kiln microVM that owns the pod IP, with the pod's containers inside it. kubelet, the CRI log files, Services, NetworkPolicy and HTTP/TCP probes keep working.

The design is [specs/2026-10-21-kiln-shim-v1-design.md](superpowers/specs/2026-10-21-kiln-shim-v1-design.md), with exec and volumes in [specs/2026-10-30-kiln-shim-exec-volumes-design.md](superpowers/specs/2026-10-30-kiln-shim-exec-volumes-design.md) and pods of several containers, CSI volumes, stats and resize in [specs/2026-12-25-kiln-shim-pods-design.md](superpowers/specs/2026-12-25-kiln-shim-pods-design.md). This page is how to run it.

## What works, and what does not yet

**Works:**
- Pods of any shape: several containers, sidecars (init containers with `restartPolicy: Always`) and init containers. They share the pod's VM, its network, `localhost`, hostname and `/dev/shm`. Each has its own root filesystem, PIDs, mounts, capabilities and limits. The VM starts with the pod's first container and ends with the pod. `shareProcessNamespace` works.
- CPU and memory limits per container, enforced by cgroups inside the VM. A container that exceeds its memory limit is `OOMKilled`, and the others live on.
- In-place resize of CPU and memory, with no restart: the VM gains memory and vCPUs up to `max_memory_mib` and `max_cpus`.
- Stats: `crictl stats`, and `kubectl top` with the kubelet setting under [Pod metrics](#pod-metrics).
- stdout and stderr (with or without a terminal), reaching the CRI log as with runc.
- Exit codes.
- Stop with SIGTERM, then SIGKILL after the grace period.
- `crictl stop`, `rm` and `rmp`.
- The pod IP, inbound and outbound, under the CNI and NetworkPolicy. Cloud metadata (`169.254.0.0/16`) and new connections to the node's own addresses are blocked for the guest.
- Cluster DNS, including search domains.
- `kubectl exec`, with and without a terminal, and exec probes.
- Volumes:
  - Secrets, ConfigMaps, projected volumes (the service-account token too) and the downward API, as read-only files in kubelet's `..data` layout. kubelet's updates reach the running guest within seconds.
  - CSI volumes, NFS and the other volume types kubelet mounts on the node, read-write or read-only, and shared with the node and other pods while the pod runs.
  - `subPath`, a file or a directory, of all of these and of an `emptyDir` on disk.
  - `emptyDir`. On disk, it lives on one disk per pod, so what an init container writes reaches the app. With `medium: Memory` it is a tmpfs in the VM. The pod's containers share both kinds.
- The termination message, and `hostAliases`.

**Not yet:**
- hostPath volumes, raw block volumes (`volumeDevices`) and a `subPath` of an `emptyDir` with `medium: Memory` (refused).
- `emptyDir` `sizeLimit` (not enforced inside the VM).
- `hostNetwork` pods (refused).
- IPv6 inside the guest.
- Device plugins, GPUs among them (refused, unless the container is privileged: then the guest's own devices are what it sees).

**Differences from runc on volumes that the node serves (CSI, NFS and the like):**
- A file lock holds inside the pod, not against other pods or the node. Don't put a database that several pods open on one.
- Access is checked as the process's user and group. NFS doesn't see its supplementary groups. POSIX ACLs are not visible.
- A mount made below the volume on the node after the pod started doesn't show up.
- Every file operation crosses the VM's boundary, so many small files are slower than on `emptyDir`.

## Resources

A VM boots with the memory its first containers need, and grows when another container starts or a resize asks for more. It gives memory back when a resize lowers the need and the guest can free it.
- With memory limits, the VM has their sum. The containers without a limit have `default_memory_mib` together. 64 MiB for the guest's kernel come on top.
- `max_memory_mib` caps it, and what goes beyond it is refused. Its default is 4 times the memory at boot, at least 4 GiB, and at most the node's memory.
- vCPUs follow the CPU limits, rounded up, from `default_cpus` to `max_cpus`.

### Pod metrics

containerd gets each container's CPU, memory and PIDs from inside the guest. kubelet reads them from containerd only with the `PodAndContainerStatsFromCRI` feature gate. Without it, kubelet reads the node's cgroups, where the pod's VM shows up as the pod's own usage but not per container.

## Node requirements

- Linux with KVM, and an unprivileged user for the VMs (`kiln` below) in the `kvm` group.
- Firecracker or Cloud Hypervisor, and vmkit's `vmkit-sandbox` helper, set up for that user as vmkit's README describes (including the AppArmor profile on Ubuntu).
- containerd 2.2 or later (the erofs snapshotter and its mount manager), with `mkfs.erofs` from erofs-utils 1.8 or later. The snapshotter loads only where the host kernel has erofs (`modprobe erofs`, and `erofs` in `/etc/modules-load.d/` to keep it), although the shim never mounts the layers on the host.
- `ip` and `tc` (iproute2), and a kernel with `cls_flower`, `cls_matchall` and `act_mirred` (every mainstream distribution kernel has them).
- A kiln kernel (vmkit's `base` profile) and a static `kiln-init`, 0.2.0 or later: the binary for the node's architecture from [the release](https://github.com/AlfonsoCampodonico/kiln/releases/tag/kiln-init-0.2.0), or one you built ([testing.md](testing.md#building-kiln-init)).

## Install

1. Put `containerd-shim-kiln-v1` on containerd's `PATH`, e.g. `/usr/local/bin`.
2. Write `/etc/kiln/shim.toml` (root-owned):

   ```toml
   user = "kiln"                                # the VMs' user; in the kvm group
   store = "/var/lib/kiln"                      # that user's directory for scratch disks
   kernel = "/var/lib/kiln/boot/vmlinux"
   init = "/usr/local/lib/kiln/kiln-init"
   vmm = "firecracker"                          # or "cloud-hypervisor"
   default_memory_mib = 1024                    # guest memory for the containers without a memory limit
   max_memory_mib = 8192                        # the most a pod's VM grows to (default: see Resources)
   max_cpus = 8                                 # the most vCPUs of a pod's VM
   scratch_disk = "4G"                          # a pod's room for its containers' writable layers
   pod_disk = "1G"                              # and, on the same disk, for its emptyDir volumes
   egress_allow = ["169.254.20.10/32"]          # e.g. NodeLocal DNSCache, despite the link-local deny
   ```

3. Configure containerd (`/etc/containerd/config.toml`, version 3):

   ```toml
   [plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.kiln]
     runtime_type = 'io.containerd.kiln.v1'
     snapshotter = 'erofs'
     sandboxer = 'podsandbox'
     [plugins.'io.containerd.cri.v1.runtime'.containerd.runtimes.kiln.options]
       ConfigPath = '/etc/kiln/shim.toml'

   [plugins.'io.containerd.cri.v1.images'.runtime_platforms.kiln]
     snapshotter = 'erofs'

   [plugins.'io.containerd.service.v1.diff-service']
     default = ['erofs', 'walking']
   [[plugins.'io.containerd.transfer.v1.local'.unpack_config]]
     platform = 'linux/amd64'                   # or linux/arm64
     snapshotter = 'erofs'
     differ = 'erofs'
   ```

   containerd must also find vmkit's helper and the VMM for the shim. For example, add `Environment=VMKIT_SANDBOX=/usr/local/bin/vmkit-sandbox` to its systemd unit, and put the VMM on its `PATH`.

4. Create the RuntimeClass:

   ```yaml
   apiVersion: node.k8s.io/v1
   kind: RuntimeClass
   metadata:
     name: kiln
   handler: kiln
   overhead:
     podFixed:
       memory: 130Mi                            # guest kernel, VMM, and the shim's processes
       cpu: 50m
   ```

   Then set `runtimeClassName: kiln` on a pod.

## Trying it with crictl

```bash
cat > pod.json <<'EOF'
{ "metadata": { "name": "p1", "namespace": "default", "uid": "p1-uid", "attempt": 1 },
  "hostname": "p1", "log_directory": "/tmp/p1", "linux": {} }
EOF
cat > ctr.json <<'EOF'
{ "metadata": { "name": "hello" }, "image": { "image": "docker.io/library/busybox:1.37" },
  "command": ["sh", "-c", "echo hello from kiln; ip addr show eth0"], "log_path": "hello.log", "linux": {} }
EOF
crictl pull docker.io/library/busybox:1.37
POD=$(crictl runp --runtime kiln pod.json)
CTR=$(crictl create "$POD" ctr.json pod.json)
crictl start "$CTR"
crictl logs "$CTR"                                   # hello from kiln, and the pod IP on eth0
crictl inspect -o go-template --template '{{.status.exitCode}}' "$CTR"
crictl rm "$CTR"; crictl stopp "$POD"; crictl rmp "$POD"
```

`scripts/shim-e2e.sh` runs these checks and more against a private containerd that leaves the system one alone (see its header for its inputs):
- echo;
- an exit code;
- a second container after the first;
- HTTP to the pod IP from the node;
- the metadata and node deny list, with another pod reachable;
- stop with an ignored SIGTERM;
- a sidecar that an app reaches on `localhost` and through an `emptyDir`, and a container that shares the pod's PIDs;
- a container killed for its memory while the sidecar lives on, reported as `OOMKilled`;
- stats, and more CPU and memory for a running container;
- exec, an exec readiness probe, a tty exec and a missing command;
- a Secret, a ConfigMap and an `emptyDir` handed from an init container to the app, then a ConfigMap update seen live, and the pod disk removed with the pod;
- a CSI-like volume read and written by another user, read-only, and through a `subPath`; the termination message; and the volumes free to unmount after the pod.

CI runs it on both VMMs (the `shim-x86_64` job).

On this repository's Lima VM:

```bash
sudo env KILN_SHIM=$T/debug/containerd-shim-kiln-v1 KILN_KERNEL=... KILN_INIT=... \
  KILN_USER=$USER VMKIT_SANDBOX=... VMM_PATH=$HOME/bin scripts/shim-e2e.sh
```

## When a pod fails

- **The pod's log.** It holds the shim's `kiln:` lines: an init failure, the VM ending without the command's exit, and the end of the guest console.
- **containerd's log.** It holds the shim's own errors:
  - a rootfs from another snapshotter (`kiln needs containerd's erofs snapshotter`);
  - a refused mount;
  - a container that needs more than `max_memory_mib`;
  - the VM worker's failures, such as the VMM not found, the device budget, or the kiln user's permissions.
- **Leftovers.** A pod's VM has its directory under `/run/kiln-shim/vm`, removed when the VM ends, and its disk under `<store>/shim-scratch`, removed when the pod ends.
