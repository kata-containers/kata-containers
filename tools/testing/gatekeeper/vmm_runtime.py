#!/usr/bin/env python3
#
# Copyright (c) 2026 IBM Corporation
#
# SPDX-License-Identifier: Apache-2.0

"""
Tells which runtime a hypervisor (vmm) name belongs to, and narrows a list of
vmms down to the runtimes a change affects

This is the one place that knows the naming convention, so the workflows that
filter their matrices and the gatekeeper that filters the required test names
cannot disagree. It must not import anything but the standard library, because
the workflows run it without installing dependencies.

Usage: vmm_runtime.py <runtimes> '<JSON list of vmms>'
Prints the JSON list of the vmms to test. The list is empty when no vmm of the
list belongs to the runtimes, and GitHub rejects an empty matrix, so a job
that can end up there has to be skipped by its caller.
"""

import json
import sys

RUNTIMES = ("go", "rust")


def runtime_of(vmm):
    """
    Get the runtime a vmm is tested with

    `dragonball` and the names ending in `-runtime-rs` use the Rust runtime
    (and so the `kata-static-tarball-<arch>` artifact), everything else the Go
    one (`kata-go-static-tarball-<arch>`)

    :param vmm: the vmm name, as used in the test matrices
    :returns: "go" or "rust"
    """
    if vmm == "dragonball" or vmm.endswith("-runtime-rs"):
        return "rust"
    return "go"


def is_tested(runtime, runtimes_to_test):
    """
    Tell whether the tests of a runtime have to run

    Anything other than "go" or "rust" (including an empty string, which is
    what a failed skipper reports) means every runtime, the safe value.

    :param runtime: "go" or "rust", the runtime to ask about
    :param runtimes_to_test: "go", "rust" or "both", as reported by the skipper
    :returns: True if the runtime is one of the runtimes to test
    """
    return runtimes_to_test not in RUNTIMES or runtime == runtimes_to_test


def filter_vmms(vmms, runtimes):
    """
    Keep the vmms of the runtime to test

    :param vmms: list of vmm names
    :param runtimes: "go", "rust" or "both", see `is_tested`
    :returns: The list of vmms to test, in the original order
    """
    return [vmm for vmm in vmms if is_tested(runtime_of(vmm), runtimes)]


def main(argv):
    """
    Print the vmms to test as JSON

    :param argv: the command line, with the runtimes and the JSON list of vmms
    :returns: The exit code
    """
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    vmms = json.loads(argv[2])
    if not isinstance(vmms, list):
        # A string or an object would be iterated over its characters or keys
        print(__doc__, file=sys.stderr)
        return 2
    print(json.dumps(filter_vmms(vmms, argv[1])))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
