#!/usr/bin/env python3
#
# Copyright (c) 2026 Kata Containers contributors
# Copyright (c) 2026 IBM Corporation
#
# SPDX-License-Identifier: Apache-2.0

"""
Maps the files changed by a branch to the set-of-tests (features) to run

The path rules live in required-tests.yaml. A path that matches no rule selects
every feature, so narrowing the selection is always opt-in.

A rule can also name the runtimes whose tests its paths affect. A rule that
does not is assumed to affect both of them, so narrowing is opt-in here too.

Nothing in here catches errors. A malformed configuration or a failing git
command must surface as a failure, rather than as a quietly smaller selection.
"""

from fnmatch import fnmatchcase
import os
import re
import subprocess
from typing import NamedTuple

import yaml

import vmm_runtime

CONFIG_PATH = os.path.join(os.path.dirname(__file__), "required-tests.yaml")
RULE_KEYS = {"paths", "features"}
OPTIONAL_RULE_KEYS = {"runtimes"}
MAPPING_KEYS = {"names", "regexps"}
RUNTIMES = vmm_runtime.RUNTIMES
# Names of the jobs whose matrix is narrowed to the runtimes to test. Such a
# job only runs the hypervisors of those runtimes, so only their names are
# required.
RUNTIME_FILTERED_KEY = "runtime_filtered_jobs"
# The values of a job's matrix, which GitHub lists in parentheses after the
# job name, separated by ", " (as in "job (a, b)")
MATRIX_VALUES = re.compile(r"\(([^()]*)\)")
# skips.py prints the test names and the regexps ';'-separated, and the
# gatekeeper splits them back on ';', so an entry containing it would
# silently become two different entries
SEPARATOR = ";"


class Selection(NamedTuple):
    """What a set of changed files selects: the set-of-tests and the runtimes"""
    features: set
    runtimes: set


def _check_string(entry, description):
    """
    Check a test name or regular expression

    :param entry: the value to check
    :param description: what the value is, for the error message
    :raises ValueError: if entry is not a separator-free string
    """
    if not isinstance(entry, str):
        raise ValueError(f"{description} must be a string: {entry}")
    if SEPARATOR in entry:
        raise ValueError(f"{description} must not contain '{SEPARATOR}', "
                         f"which separates the printed entries: {entry}")


def _check_entries(entries, description):
    """
    Check a list of test names or regular expressions

    :param entries: the value to check
    :param description: what the value is, for the error message
    :raises ValueError: if entries is not a list of separator-free strings
    """
    if not isinstance(entries, list):
        raise ValueError(f"{description} must be a list of strings: {entries}")
    for number, entry in enumerate(entries, 1):
        _check_string(entry, f"{description} entry {number}")


def load_config(path=CONFIG_PATH):
    """
    Read and validate the configuration

    :param path: path to the YAML configuration
    :returns: The parsed configuration
    :raises ValueError: if the configuration is malformed
    """
    with open(path, "r", encoding="utf8") as config_fd:
        config = yaml.safe_load(config_fd)
    validate_config(config)
    return config


def _validate_mapping(mapping):
    """
    Check the set-of-tests mapping

    :param mapping: the "mapping" section of the configuration
    :raises ValueError: if the mapping is malformed
    """
    for feature, values in mapping.items():
        if not isinstance(values, dict) or set(values) - MAPPING_KEYS:
            raise ValueError(f"mapping '{feature}' must be a mapping with at "
                             f"most the keys {sorted(MAPPING_KEYS)}: {values}")
        if "names" in values:
            _check_entries(values["names"], f"mapping '{feature}': 'names'")
        if "regexps" in values:
            _check_string(values["regexps"],
                          f"mapping '{feature}': 'regexps'")


def _validate_rule(number, rule, known_features):
    """
    Check a path rule

    :param number: position of the rule, for the error message
    :param rule: the rule to check
    :param known_features: the set-of-tests a rule may select
    :raises ValueError: if the rule is malformed
    """
    if (not isinstance(rule, dict) or not RULE_KEYS <= set(rule)
            or set(rule) - RULE_KEYS - OPTIONAL_RULE_KEYS):
        raise ValueError(f"paths rule {number} must have the keys "
                         f"{sorted(RULE_KEYS)} and may only add "
                         f"{sorted(OPTIONAL_RULE_KEYS)}: {rule}")
    for key in sorted(set(rule)):
        if not isinstance(rule[key], list) or not all(
                isinstance(_, str) for _ in rule[key]):
            raise ValueError(f"paths rule {number}: '{key}' must be a "
                             f"list of strings: {rule}")
    if not rule["paths"]:
        raise ValueError(f"paths rule {number} has no patterns: {rule}")
    unknown_features = set(rule["features"]) - known_features
    if unknown_features:
        raise ValueError(f"paths rule {number} uses unknown features "
                         f"{sorted(unknown_features)}, "
                         f"known: {sorted(known_features)}")
    unknown_runtimes = set(rule.get("runtimes", ())) - set(RUNTIMES)
    if unknown_runtimes:
        raise ValueError(f"paths rule {number} uses unknown runtimes "
                         f"{sorted(unknown_runtimes)}, "
                         f"known: {list(RUNTIMES)}")


def validate_config(config):
    """
    Reject a configuration that would silently select the wrong tests

    A misspelled feature in a rule would otherwise drop that feature's
    coverage from every path the rule matches, and a wrong type in the
    mapping or the always-required lists would crash or corrupt the
    required-jobs output.

    :param config: the parsed configuration
    :raises ValueError: if the configuration is malformed
    """
    if not isinstance(config, dict):
        raise ValueError("The configuration must be a mapping")
    for key in ("paths", "mapping"):
        if not config.get(key):
            raise ValueError(f"'{key}' is missing or empty")
    for key in ("required_tests", "required_regexps", RUNTIME_FILTERED_KEY):
        # An empty YAML value parses as None, meaning no entries
        if config.get(key) is not None:
            _check_entries(config[key], f"'{key}'")
    _validate_mapping(config["mapping"])
    known_features = set(config["mapping"])
    for number, rule in enumerate(config["paths"], 1):
        _validate_rule(number, rule, known_features)


def changed_files(target_branch):
    """
    Get the files changed in HEAD since it diverged from `target_branch`

    Diffing against the merge base, rather than the tip of the target branch,
    means that changes merged upstream after the branch was created are not
    counted as part of this change. Uncommitted edits are ignored as well.

    :param target_branch: branch to compare to
    :returns: List of changed file paths
    """
    base = subprocess.check_output(
        ["git", "merge-base", "HEAD", f"origin/{target_branch}"]).decode().strip()
    # Disabling rename detection reports both sides of a move
    cmd = ["git", "diff", "--no-renames", "--name-only", "-z", base, "HEAD"]
    return [os.fsdecode(_) for _ in subprocess.check_output(cmd).split(b'\0')
            if _]


def matching_rule(changed_file, config):
    """
    Find the rule that decides what a changed file selects

    The first rule with a pattern matching the file decides, so rules are
    sorted by order of importance.

    :param changed_file: changed file path
    :param config: the validated configuration
    :returns: The rule, or None when the file is not mapped
    """
    for rule in config["paths"]:
        if any(fnmatchcase(changed_file, pattern)
               for pattern in rule["paths"]):
            return rule
    return None


def get_selection(changed, config):
    """
    Map changed files to the to-be-tested set-of-tests and runtimes

    The first rule with a pattern matching a file decides that file's
    contribution, so rules are sorted by order of importance. A file matching
    no rule selects every feature and affects every runtime, and so does a
    file matching a rule that does not name any runtime, so narrowing is
    opt-in.

    :param changed: List of changed file paths
    :param config: the validated configuration
    :returns: The Selection of set-of-tests and runtimes
    """
    enabled_features = set()
    runtimes = set()
    for changed_file in changed:
        rule = matching_rule(changed_file, config)
        if rule is None:
            # Untreated changed_file, run all tests
            return Selection(set(config["mapping"]), set(RUNTIMES))
        enabled_features.update(rule["features"])
        runtimes.update(rule.get("runtimes", RUNTIMES))
    return Selection(enabled_features, runtimes)


def runtimes_label(runtimes):
    """
    Name the runtimes to test, as the workflows expect to receive them

    Nothing to narrow down to (no changes, or only changes that affect no
    runtime) is reported as "both", the safe value.

    :param runtimes: Set of runtimes, as returned by `get_selection`
    :returns: "go", "rust" or "both"
    """
    if runtimes == {"go"}:
        return "go"
    if runtimes == {"rust"}:
        return "rust"
    return "both"


def is_job(name, job):
    """
    Tell whether a required name is one of the jobs of a matrix

    :param name: the required name
    :param job: the name of the job, without its matrix values
    :returns: True if the name is the job's, followed by its matrix values
    """
    return name == job or name.startswith(f"{job} (")


def _job_runtime(name, job):
    """
    Get the runtime a job of a matrix is tested with, from its name

    The position of the hypervisor among the matrix values differs from job to
    job, so every value is looked at. The job uses the Rust runtime if any of
    them is a Rust hypervisor, and the Go one otherwise.

    :param name: the required name, the job followed by its matrix values
    :param job: the name of the job, without its matrix values
    :returns: "go" or "rust"
    :raises ValueError: if the name lists no matrix values
    """
    values = [value for group in MATRIX_VALUES.findall(name[len(job):])
              for value in group.split(", ")]
    if not values:
        raise ValueError(f"'{name}' lists no matrix values after the runtime "
                         f"filtered job '{job}'")
    if any(vmm_runtime.runtime_of(value) == "rust" for value in values):
        return "rust"
    return "go"


def filter_required_names(names, runtimes, config):
    """
    Drop the required names of the jobs that are not scheduled

    A job registered as runtime filtered only runs the hypervisors of the
    runtimes to test, so requiring the others would block the pull request
    for jobs that never run. The names of the other jobs are kept.

    :param names: the required job names
    :param runtimes: "go", "rust" or "both", as returned by `runtimes_label`
    :param config: the validated configuration
    :returns: The names that are still required, in the original order
    :raises ValueError: if the name of a runtime filtered job lists no values
    """
    jobs = config.get(RUNTIME_FILTERED_KEY) or []
    kept = []
    for name in names:
        matched = next((job for job in jobs if is_job(name, job)), None)
        if matched is None or vmm_runtime.is_tested(
                _job_runtime(name, matched), runtimes):
            kept.append(name)
    return kept
