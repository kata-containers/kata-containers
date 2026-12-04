#!/usr/bin/env python3
# Copyright (c) 2026 NVIDIA Corporation
# SPDX-License-Identifier: Apache-2.0

"""Exercise Make backend selection and staged installation without compiling Rust."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

RUNTIME = Path(__file__).resolve().parents[1]
CONFIGS = {
    "cloud-hypervisor": "configuration-clh-runtime-rs.toml",
    "dragonball": "configuration-dragonball.toml",
    "firecracker": "configuration-rs-fc.toml",
    "openvmm": "configuration-openvmm-azure-runtime-rs.toml",
    "qemu": "configuration-qemu-runtime-rs.toml",
    "remote": "configuration-remote.toml",
}


class BackendBuildTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.runtime = self.root / "src/runtime-rs"
        self.runtime.mkdir(parents=True)
        for name in ("Makefile", "VERSION", "Cargo.toml"):
            shutil.copyfile(RUNTIME / name, self.runtime / name)
        (self.runtime / "crates/shim/src").mkdir(parents=True)
        shutil.copyfile(
            RUNTIME / "crates/shim/src/config.rs.in",
            self.runtime / "crates/shim/src/config.rs.in",
        )
        for name in ("arch", "config"):
            shutil.copytree(
                RUNTIME / name, self.runtime / name,
                ignore=shutil.ignore_patterns("*.toml"),
            )
        shutil.copyfile(RUNTIME.parents[1] / "utils.mk", self.root / "utils.mk")
        self.bin = self.root / "bin"
        self.bin.mkdir()
        cargo = self.bin / "cargo"
        cargo.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, pathlib, sys\n"
            "args = sys.argv[1:]\n"
            "if args[0] == 'build':\n"
            "    with open(os.environ['TEST_CARGO_LOG'], 'a') as log:\n"
            "        log.write(json.dumps(args) + '\\n')\n"
            "    target = args[args.index('--target') + 1]\n"
            "    profile = 'release' if '--release' in args else 'debug'\n"
            "    binary = pathlib.Path(os.environ['CARGO_TARGET_DIR']) / target / profile / 'containerd-shim-kata-v2'\n"
            "    binary.parent.mkdir(parents=True, exist_ok=True)\n"
            "    binary.write_text('fixture shim')\n"
        )
        cargo.chmod(0o755)
        self.log = self.root / "cargo.log"
        self.env = dict(os.environ)
        for name in ("RUNTIME_RS_BACKENDS", "HYPERVISOR", "MAKEFLAGS", "MFLAGS"):
            self.env.pop(name, None)
        self.env.update(
            PATH=f"{self.bin}:{self.env['PATH']}",
            TEST_CARGO_LOG=str(self.log),
            CARGO_TARGET_DIR=str(self.root / "target"),
        )

    def make(self, *args, succeeds=True):
        result = subprocess.run(
            ["make", "--no-print-directory", "-C", str(self.runtime),
             "ARCH=x86_64", "LIBC=gnu", "BUILD_TYPE=debug", "PREFIX=/opt/kata",
             f"DESTDIR={self.root / 'install'}", *args],
            env=self.env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            check=False,
        )
        if succeeds:
            self.assertEqual(result.returncode, 0, result.stdout)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout)
        return result.stdout

    def builds(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def installed(self):
        return self.root / "install/opt/kata/share/defaults/kata-containers/runtime-rs"

    def test_individual_backends(self):
        for backend, default in CONFIGS.items():
            with self.subTest(backend=backend):
                shutil.rmtree(self.root / "install", ignore_errors=True)
                self.make(f"RUNTIME_RS_BACKENDS={backend}", "runtime", "install-configs")
                args = self.builds()[-1]
                self.assertIn("--no-default-features", args)
                self.assertEqual(args[args.index("--features") + 1], backend)
                directory = self.installed()
                self.assertEqual(os.readlink(directory / "configuration.toml"), default)
                names = {path.name for path in directory.iterdir()} - {"configuration.toml"}
                if backend == "qemu":
                    self.assertTrue(names)
                    self.assertTrue(all(name.startswith("configuration-qemu-") for name in names))
                elif backend == "cloud-hypervisor":
                    self.assertEqual(names, {default, "configuration-clh-azure-runtime-rs.toml"})
                else:
                    self.assertEqual(names, {default})
                self.assertTrue((directory / "configuration.toml").is_file())

    def test_default_build_is_preserved(self):
        self.make("runtime", "install-configs")
        args = self.builds()[-1]
        self.assertNotIn("--no-default-features", args)
        self.assertEqual(args[args.index("--features") + 1], "dragonball,openvmm")
        names = {path.name for path in self.installed().iterdir()}
        self.assertTrue(set(CONFIGS.values()).issubset(names))
        self.assertEqual(os.readlink(self.installed() / "configuration.toml"), CONFIGS["qemu"])

    def test_explicit_config_generation_with_backend_selection(self):
        backends = ("cloud-hypervisor", "openvmm")
        configs = [f"config/{CONFIGS[backend]}" for backend in backends]
        self.make("RUNTIME_RS_BACKENDS=dragonball", *configs)
        self.make("RUNTIME_RS_BACKENDS=dragonball", "install-configs")
        for backend, config in zip(backends, configs):
            self.assertTrue((self.runtime / config).is_file())
            self.assertFalse((self.installed() / CONFIGS[backend]).exists())

    def test_powerpc_qemu_rewrite_follows_install_selection(self):
        self.make("ARCH=powerpc64le", "RUNTIME_RS_BACKENDS=remote", "install-configs")
        qemu = self.installed() / CONFIGS["qemu"]
        self.assertFalse(qemu.exists())
        self.assertTrue((self.installed() / "configuration.toml").is_file())

        for backends in ("qemu", "remote,qemu"):
            with self.subTest(backends=backends):
                shutil.rmtree(self.root / "install")
                self.make("ARCH=powerpc64le", f"RUNTIME_RS_BACKENDS={backends}", "install-configs")
                self.assertIn(
                    'initrd = "/opt/kata/share/kata-containers/kata-containers-initrd.img"',
                    qemu.read_text().splitlines(),
                )

    def test_switching_features_reinvokes_cargo(self):
        self.make("runtime")
        self.make("RUNTIME_RS_BACKENDS=dragonball", "runtime")
        self.make("RUNTIME_RS_BACKENDS=qemu", "runtime")
        self.assertEqual(len(self.builds()), 3)
        self.assertEqual(self.builds()[-1][-2:], ["--features", "qemu"])

    def test_multiple_backends_and_default_override(self):
        self.make("RUNTIME_RS_BACKENDS=dragonball,qemu", "HYPERVISOR=qemu", "install-configs")
        self.assertEqual(os.readlink(self.installed() / "configuration.toml"), CONFIGS["qemu"])
        self.assertTrue((self.installed() / CONFIGS["dragonball"]).is_file())
        self.assertFalse((self.installed() / CONFIGS["firecracker"]).exists())
        self.make("RUNTIME_RS_BACKENDS=remote,qemu", "install-configs")
        self.assertEqual(os.readlink(self.installed() / "configuration.toml"), CONFIGS["remote"])

    def test_invalid_selections_fail(self):
        for args in (
            ("RUNTIME_RS_BACKENDS=unknown",),
            ("RUNTIME_RS_BACKENDS=,",),
            ("RUNTIME_RS_BACKENDS=dragonball", "HYPERVISOR=qemu"),
            ("RUNTIME_RS_BACKENDS=dragonball", "ARCH=s390x"),
        ):
            with self.subTest(args=args):
                self.make(*args, "runtime", succeeds=False)
        self.assertFalse(self.log.exists())

    def test_arm_configuration_availability(self):
        for backend in ("cloud-hypervisor", "remote"):
            with self.subTest(backend=backend):
                self.make(f"RUNTIME_RS_BACKENDS={backend}", "ARCH=aarch64", "install-configs")
                self.assertTrue((self.installed() / "configuration.toml").is_file())


if __name__ == "__main__":
    unittest.main()
