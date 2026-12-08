#!/usr/bin/env python3
#
# Copyright (c) 2026 IBM Corporation
#
# SPDX-License-Identifier: Apache-2.0

"""
Tests that the workflows whose matrix is narrowed to the runtimes to test and
the required names of the gatekeeper agree on which jobs run

To convert another job, follow the sample usage of filter-vmms.yaml, register
the job in "runtime_filtered_jobs" and add a row to PILOTS.
"""

import itertools
import os
import unittest
from collections import namedtuple

import yaml

import selection
import vmm_runtime

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.join(HERE, "..", "..", "..")
WORKFLOWS = os.path.join(REPO, ".github", "workflows")
FILTER_WORKFLOW = "./.github/workflows/filter-vmms.yaml"
FILTER_OUTPUT = "${{ fromJSON(needs.%s.outputs.vmms) }}"
RUNTIMES_INPUT = "${{ inputs.runtimes }}"

# A job that filters its matrix:
#   workflow:  the workflow file the job is in
#   job:       the id of the job, whose `vmm` matrix axis is filtered
#   filter:    the id of the job that calls filter-vmms.yaml in that workflow
#   name:      the required name of the job, without its matrix values
#   caller:    the id of the job of ci.yaml that calls the workflow
Pilot = namedtuple("Pilot", ["workflow", "job", "filter", "name", "caller"])

PILOTS = [
    Pilot("basic-ci-amd64.yaml", "run-containerd-stability", "filter-vmms",
          "Kata Containers CI / kata-containers-ci-on-push / "
          "run-basic-amd64-tests / run-containerd-stability",
          "run-basic-amd64-tests"),
]

# Values the gatekeeper can pass instead of go, rust or both: all mean both
UNEXPECTED_RUNTIMES = ("", "bogus", "GO", "go,rust")


def load_workflow(name):
    with open(os.path.join(WORKFLOWS, name), encoding="utf-8") as workflow:
        return yaml.safe_load(workflow)


def call_inputs(workflow):
    # PyYAML reads the "on" key as the boolean True
    triggers = workflow["on"] if "on" in workflow else workflow[True]
    return triggers["workflow_call"]["inputs"]


def expected_names(pilot, job, vmms):
    """
    The required names GitHub gives the jobs of a matrix

    The values of the name follow the declaration order of the axes of the
    matrix, as GitHub's check names do
    """
    axes = {axis: vmms if axis == "vmm" else values
            for axis, values in job["strategy"]["matrix"].items()}
    return {f"{pilot.name} ({', '.join(values)})"
            for values in itertools.product(*axes.values())}


class PilotTests:
    """The tests of the pilots, run for one of them by the subclasses"""

    def setUp(self):
        self.config = selection.load_config()
        self.workflow = load_workflow(self.pilot.workflow)
        self.job = self.workflow["jobs"][self.pilot.job]
        self.filter_job = self.workflow["jobs"][self.pilot.filter]

    def required_names(self):
        return {name
                for mapping in self.config["mapping"].values()
                for name in mapping.get("names", [])
                if selection.is_job(name, self.pilot.name)}

    def vmms(self):
        # The list is a JSON string, which is also valid YAML
        return yaml.safe_load(self.filter_job["with"]["vmms"])

    def test_the_job_is_registered(self):
        self.assertIn(self.pilot.name, self.config["runtime_filtered_jobs"])

    def test_the_workflow_filters_the_vmms_of_the_runtimes_input(self):
        self.assertEqual(self.filter_job["uses"], FILTER_WORKFLOW)
        self.assertEqual(self.filter_job["with"]["runtimes"], RUNTIMES_INPUT)
        runtimes = call_inputs(self.workflow)["runtimes"]
        self.assertEqual(runtimes["default"], "both")

    def test_the_matrix_comes_from_the_filter_job(self):
        self.assertIn(self.pilot.filter, self.job["needs"])
        self.assertEqual(self.job["strategy"]["matrix"]["vmm"],
                         FILTER_OUTPUT % self.pilot.filter)
        # include and exclude would add or remove jobs this test cannot see
        matrix = self.job["strategy"]["matrix"]
        self.assertFalse({"include", "exclude"} & set(matrix))

    def test_ci_passes_the_runtimes_on(self):
        ci = load_workflow("ci.yaml")
        caller = ci["jobs"][self.pilot.caller]
        self.assertEqual(caller["uses"],
                         f"./.github/workflows/{self.pilot.workflow}")
        self.assertEqual(caller["with"]["runtimes"], RUNTIMES_INPUT)
        self.assertEqual(call_inputs(ci)["runtimes"]["default"], "both")

    def test_every_runtime_keeps_a_vmm(self):
        # GitHub rejects an empty matrix, and this job has no 'if' to skip it
        for runtimes in selection.RUNTIMES:
            with self.subTest(runtimes=runtimes):
                self.assertTrue(vmm_runtime.filter_vmms(self.vmms(), runtimes))

    def test_all_the_vmms_are_required_when_nothing_narrows(self):
        self.assertEqual(self.required_names(),
                         expected_names(self.pilot, self.job, self.vmms()))

    def test_the_required_names_are_the_ones_scheduled(self):
        for runtimes in ("go", "rust", "both") + UNEXPECTED_RUNTIMES:
            with self.subTest(runtimes=runtimes):
                scheduled = expected_names(
                    self.pilot, self.job,
                    vmm_runtime.filter_vmms(self.vmms(), runtimes))
                required = selection.filter_required_names(
                    sorted(self.required_names()), runtimes, self.config)
                self.assertEqual(set(required), scheduled)

    def test_a_runtime_tree_change_narrows_the_required_names(self):
        # The path rules, the label sent to the workflows and the filtering of
        # the required names together
        for path, runtimes in (("src/runtime/pkg/x.go", "go"),
                               ("src/runtime-rs/crates/x.rs", "rust"),
                               ("src/dragonball/src/x.rs", "rust"),
                               ("src/agent/src/x.rs", "both")):
            with self.subTest(path=path):
                label = selection.runtimes_label(
                    selection.get_selection([path], self.config).runtimes)
                self.assertEqual(label, runtimes)
                scheduled = expected_names(
                    self.pilot, self.job,
                    vmm_runtime.filter_vmms(self.vmms(), label))
                required = selection.filter_required_names(
                    sorted(self.required_names()), label, self.config)
                self.assertEqual(set(required), scheduled)


class FilterWorkflowTests(unittest.TestCase):
    """The properties of filter-vmms.yaml that do not depend on a pilot"""

    def checkout_step(self):
        job = load_workflow("filter-vmms.yaml")["jobs"]["filter-vmms"]
        return next(step for step in job["steps"]
                    if step.get("uses", "").startswith("actions/checkout@"))

    def test_the_script_is_not_taken_from_the_pull_request_head(self):
        # Without a ref the checkout is the revision of the workflow, the
        # base branch for pull_request_target. The head of a pull request that
        # predates vmm_runtime.py does not have it, and a pull request must not
        # be able to change its own filter.
        options = self.checkout_step().get("with", {})
        self.assertNotIn("ref", options)
        self.assertNotIn("allow-unsafe-pr-checkout", options)
        self.assertNotIn("commit-hash", call_inputs(
            load_workflow("filter-vmms.yaml")))


def make_tests(pilot):
    name = "".join(part.capitalize() for part in pilot.job.split("-"))
    return type(f"{name}Tests", (PilotTests, unittest.TestCase),
                {"pilot": pilot})


for _pilot in PILOTS:
    _tests = make_tests(_pilot)
    globals()[_tests.__name__] = _tests
del _tests


if __name__ == "__main__":
    unittest.main()
