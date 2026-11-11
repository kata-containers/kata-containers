# Kata Deploy

kata-deploy installs Kata Containers on Kubernetes nodes and creates Kubernetes
`RuntimeClass` resources. See the website documentation for:

- [Installation](https://kata-containers.github.io/kata-containers/installation/#install-on-kubernetes-with-helm-recommended)
- [RuntimeClass selection](https://kata-containers.github.io/kata-containers/kata-deploy-runtimeclasses/)
- [Helm configuration](https://kata-containers.github.io/kata-containers/helm-configuration/)

Select containerd's sandbox controller with
`shims.<name>.containerd.sandboxer`: `podsandbox` is the default, also when the
value is unset or empty; `shim` selects SandboxAPI, which needs a Rust runtime
and containerd 2 or newer. A `shim` request that cannot be honoured fails the
installation; kata-deploy does not substitute `podsandbox`. The NVIDIA CPU/GPU
Helm profiles select `shim` for their Rust runtimes, including GPU SNP/TDX
profiles, and retain `podsandbox` for Go runtimes. Override a custom runtime
with
`customRuntimes.runtimes.<name>.containerd.sandboxer`; omission inherits its base
shim's setting. Debug and devkit variants inherit their base setting too.

For SandboxAPI, kata-deploy sets `runtime_type` to the absolute Rust shim path:
containerd's sandbox controller does not use the CRI `runtime_path` override
when starting the shim. This supports custom installation directories and
handler names without adding shim aliases to the containerd service's PATH.
Each handler retains its own `options.ConfigPath`.

With containerd 2.4 or newer, handlers using SandboxAPI also set
`disable_pause_image_pull = true`, avoiding the unused pause image download.
The setting is omitted for older versions and removed when a handler is
switched back to `podsandbox`, which still needs that image. Custom, debug and
devkit handlers follow the same selection.

Before writing a handler that uses SandboxAPI, kata-deploy asks the running
daemon, through containerd's introspection service, whether its `shim` sandbox
controller is there and initialized; no `ctr` installation is required. The
query is bounded. A missing, disabled or failed controller, or a daemon that
cannot be reached, fails the installation with the reason.

When SandboxAPI is requested, the install CRI stage mounts the socket's parent
directory read-only and probes the distro-aware `containerd.runtimeSocket`.
A missing socket does not prevent the install pod from starting, so that the
failure is reported by kata-deploy itself. With `selinux.enabled` on an
enforcing node, the confined CRI stage is not allowed to connect to that
socket, so a `shim` request fails there too; this change does not broaden the
SELinux policy.
Explicitly empty custom-runtime settings select `podsandbox`; omission inherits
the base setting.

When switching an existing deployment to SandboxAPI with agent policy
enforcement, regenerate its policies with the matching genpolicy version before
starting new pods. Older policies reject the guest-local resolver and hostname
sources under `/run/kata-containers/sandbox/`. The agent copies these files into
each container's bundle before mounting them, so writable mounts cannot change
the sandbox templates or sibling containers' files. Explicit workload mounts
take precedence.

A policy admits pods created through one API only, the one named by
`cluster_config.runtime_api` in the genpolicy settings. The shipped settings
select `task`, for `podsandbox`; generate the policies of pods that run on a
handler using the `shim` sandboxer with the `30-sandbox-api-drop-in.json`
genpolicy drop-in, which selects `sandbox`. A `sandbox` policy permits the
guest-local system-file sources and has no pause container entry, a `task`
policy permits the host-shared sources and has one, and each rejects the pods
of the other API. kata-deploy never changes the sandboxer a handler was
installed with, so the two cannot drift apart without a change to the Helm
values.

The `CreateSandboxRequest` policy only accepts the hostname kubelet assigns to
the pod. The resolver configuration, like the DNS traffic itself, remains
host-provided, and the policy does not constrain it.
