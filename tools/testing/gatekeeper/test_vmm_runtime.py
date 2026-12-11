#!/usr/bin/env python3
#
# Copyright (c) 2026 IBM Corporation
#
# SPDX-License-Identifier: Apache-2.0

"""Tests for narrowing a list of vmms down to the runtimes to test"""

import contextlib
import io
import json
import unittest

import vmm_runtime

# The vmms of the run-containerd-stability matrix in basic-ci-amd64.yaml
PILOT_VMMS = ["clh", "clh-runtime-rs", "dragonball", "qemu", "qemu-runtime-rs"]


class RuntimeOfTests(unittest.TestCase):
    def test_go_vmms(self):
        for vmm in ("clh", "qemu", "fc", "stratovirt", "qemu-coco-dev",
                    "qemu-snp", "clh-azure"):
            with self.subTest(vmm=vmm):
                self.assertEqual(vmm_runtime.runtime_of(vmm), "go")

    def test_runtime_rs_vmms(self):
        for vmm in ("clh-runtime-rs", "qemu-runtime-rs",
                    "qemu-coco-dev-runtime-rs", "openvmm-azure-runtime-rs"):
            with self.subTest(vmm=vmm):
                self.assertEqual(vmm_runtime.runtime_of(vmm), "rust")

    def test_dragonball_is_rust(self):
        self.assertEqual(vmm_runtime.runtime_of("dragonball"), "rust")

    def test_the_suffix_must_end_the_name(self):
        self.assertEqual(vmm_runtime.runtime_of("runtime-rs-qemu"), "go")
        self.assertEqual(vmm_runtime.runtime_of("dragonball-x"), "go")


class IsTestedTests(unittest.TestCase):
    def test_a_runtime_is_tested_when_it_is_the_one_to_test(self):
        self.assertTrue(vmm_runtime.is_tested("go", "go"))
        self.assertTrue(vmm_runtime.is_tested("rust", "rust"))

    def test_a_runtime_is_not_tested_when_the_other_one_is(self):
        self.assertFalse(vmm_runtime.is_tested("go", "rust"))
        self.assertFalse(vmm_runtime.is_tested("rust", "go"))

    def test_both_tests_every_runtime(self):
        for runtime in vmm_runtime.RUNTIMES:
            self.assertTrue(vmm_runtime.is_tested(runtime, "both"))

    def test_anything_unexpected_tests_every_runtime(self):
        # An empty value is what a crashed skipper hands over
        for runtimes in ("", "other", "GO", "go,rust", None):
            for runtime in vmm_runtime.RUNTIMES:
                with self.subTest(runtimes=runtimes, runtime=runtime):
                    self.assertTrue(vmm_runtime.is_tested(runtime, runtimes))


class FilterVmmsTests(unittest.TestCase):
    def test_go_keeps_the_go_vmms(self):
        self.assertEqual(vmm_runtime.filter_vmms(PILOT_VMMS, "go"),
                         ["clh", "qemu"])

    def test_rust_keeps_the_rust_vmms(self):
        self.assertEqual(vmm_runtime.filter_vmms(PILOT_VMMS, "rust"),
                         ["clh-runtime-rs", "dragonball", "qemu-runtime-rs"])

    def test_both_keeps_everything(self):
        self.assertEqual(vmm_runtime.filter_vmms(PILOT_VMMS, "both"),
                         PILOT_VMMS)

    def test_anything_unexpected_keeps_everything(self):
        # An empty value is what a crashed skipper hands over
        for runtimes in ("", "other", "GO", "go,rust", None):
            with self.subTest(runtimes=runtimes):
                self.assertEqual(vmm_runtime.filter_vmms(PILOT_VMMS, runtimes),
                                 PILOT_VMMS)

    def test_the_order_is_kept(self):
        self.assertEqual(
            vmm_runtime.filter_vmms(["qemu-runtime-rs", "clh", "dragonball"],
                                    "rust"),
            ["qemu-runtime-rs", "dragonball"])

    def test_the_two_runtimes_partition_the_list(self):
        go = vmm_runtime.filter_vmms(PILOT_VMMS, "go")
        rust = vmm_runtime.filter_vmms(PILOT_VMMS, "rust")
        self.assertEqual(sorted(go + rust), sorted(PILOT_VMMS))
        self.assertFalse(set(go) & set(rust))

    def test_no_vmm_of_the_runtime_gives_an_empty_list(self):
        self.assertEqual(vmm_runtime.filter_vmms(["clh", "qemu"], "rust"), [])
        self.assertEqual(vmm_runtime.filter_vmms(["dragonball"], "go"), [])
        self.assertEqual(vmm_runtime.filter_vmms([], "go"), [])

    def test_the_input_is_not_modified(self):
        vmms = list(PILOT_VMMS)
        vmm_runtime.filter_vmms(vmms, "both").append("another")
        vmm_runtime.filter_vmms(vmms, "go")
        self.assertEqual(vmms, PILOT_VMMS)


class MainTests(unittest.TestCase):
    def run_main(self, *args):
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout), \
                contextlib.redirect_stderr(io.StringIO()):
            code = vmm_runtime.main(["vmm_runtime.py", *args])
        return code, stdout.getvalue()

    def test_prints_the_filtered_list_as_json(self):
        code, output = self.run_main("rust", json.dumps(PILOT_VMMS))
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(output),
                         ["clh-runtime-rs", "dragonball", "qemu-runtime-rs"])

    def test_the_output_can_be_a_matrix(self):
        # The workflows hand the output to fromJSON(), on one line
        _, output = self.run_main("both", json.dumps(PILOT_VMMS))
        self.assertEqual(len(output.splitlines()), 1)

    def test_an_empty_list_is_printed_not_an_error(self):
        code, output = self.run_main("rust", '["clh"]')
        self.assertEqual(code, 0)
        self.assertEqual(json.loads(output), [])

    def test_wrong_arguments_are_rejected(self):
        for args in ((), ("go",), ("go", "[]", "extra")):
            with self.subTest(args=args):
                code, output = self.run_main(*args)
                self.assertEqual(code, 2)
                self.assertEqual(output, "")

    def test_a_json_value_that_is_not_a_list_is_rejected(self):
        # A string would be filtered character by character, an object by key
        for vmms in ('"clh"', '{"clh": 1}', "1", "null"):
            with self.subTest(vmms=vmms):
                code, output = self.run_main("both", vmms)
                self.assertEqual(code, 2)
                self.assertEqual(output, "")

    def test_malformed_json_is_not_swallowed(self):
        with self.assertRaises(json.JSONDecodeError):
            self.run_main("go", "[clh")


if __name__ == "__main__":
    unittest.main()
