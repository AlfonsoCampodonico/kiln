# Building Dockerfiles: `kiln build`

`kiln build [-f Dockerfile] [-t NAME] CONTEXT` builds a Dockerfile and stores the result as a kiln image. kiln has no Dockerfile engine: it runs a builder you have installed and converts what it built.

```bash
kiln build .                                      # tagged <directory name>:latest
kiln build -t app:1 -f docker/Dockerfile.prod --target prod --build-arg VERSION=1.2 .
kiln build --secret id=npm,src=$HOME/.npmrc .     # for RUN --mount=type=secret,id=npm
kiln build --platform linux/amd64 --platform linux/arm64 .
kiln run app:1
```

## Which builder

`--builder auto`, the default, takes the first of these that can build here, and says which. When an installed one is passed over, kiln says why.

| `--builder` | Runs | Can build here when |
|---|---|---|
| `potter` | [`potter build`](https://github.com/AlfonsoCampodonico/potter), `RUN` steps in kiln microVMs | `potter` is on `PATH`, on Linux, `/dev/kvm` opens, and the platform is the host's |
| `buildkit` | `buildctl` when `$BUILDKIT_HOST` is set, else `docker buildx` | BuildKit answers, and can export OCI (below) |
| `podman` | `podman build` | `podman info` works |
| `buildah` | `buildah build` | `buildah info` works |

- Once a builder has started, kiln never tries another. potter refuses a few forms (`ADD` of a URL, for one), naming the line; `--builder buildkit` takes them.
- `--executor ns` has potter run steps in Linux namespaces instead of microVMs. It needs no KVM and isolates less, so kiln never chooses it for you.
- **Docker without the containerd image store cannot export OCI images.** kiln then prints the command that creates a builder which can (`docker buildx create --name kiln --driver docker-container --use`), and never runs it itself.
- Podman and Buildah keep the layers they built in their own storage, untagged, as the cache of the next build. `podman image prune` removes them.

## Platforms

`--platform` is repeatable; several make one multi-platform image. A `RUN` step for another architecture needs emulators (binfmt and QEMU) where the builder runs. Without them the builder reports `exec format error`, and kiln says how to install them.

Podman and Buildah can take a `FROM scratch` stage built for one platform from their cache for another. kiln notices that the platform is missing and suggests `--no-cache`.

## Other flags

- `--secret` takes `id=ID,src=FILE`, the form that every builder has.
- `--max-layers` and `--boot-layers` are `kiln convert`'s. The pinned kernel and kiln-init are fetched before the build starts, so a machine that cannot reach ghcr.io fails at once; there, use `--boot-layers none` ([running.md](running.md#what-boots)).
- `--json` prints a summary on stdout. The builder's output always goes to stderr.
- Exit codes: 0, 1 when the build failed, 2 for a bad flag, 130 when it was interrupted. A failed build leaves the name as it was.

## The contract with potter

potter writes kiln images into the store itself, so there is nothing to convert. kiln runs, with `KILN_HOME` set to its store and the rest of the environment passed on (`POTTER_*` included):

```
potter build --progress json --executor vm|ns --file DOCKERFILE --tag NAME
    [--stage STAGE] [--build-arg KEY[=VALUE]]... [--secret id=ID,src=FILE]...
    [--no-cache] [--max-layers N] -- CONTEXT
```

- stdout is one JSON event per line. Exactly one `target_built` event ends a build that worked, and its `digest` is the image in the store. kiln shows the events it knows and ignores others. stderr is for people and passes through.
- The image is tagged `NAME` before potter exits 0. A failure leaves the name alone.
- Exit codes: 1 a step failed, 2 the Dockerfile or a flag was refused, 3 a sandbox violation, 4 the machine lacks something.
- potter's images have no kernel or kiln-init layer. kiln adds the pinned ones and moves the name to that image, unless `--boot-layers none`.
