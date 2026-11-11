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
installation; kata-deploy does not substitute `podsandbox`. Override a custom
runtime with
`customRuntimes.runtimes.<name>.containerd.sandboxer`; omission inherits its base
shim's setting. Debug and devkit variants inherit their base setting too.

For SandboxAPI, kata-deploy sets `runtime_type` to the absolute Rust shim path:
containerd's sandbox controller does not use the CRI `runtime_path` override
when starting the shim. This supports custom installation directories and
handler names without adding shim aliases to the containerd service's PATH.
Each handler retains its own `options.ConfigPath`.
