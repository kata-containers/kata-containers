---
name: field-report
description: Assemble evidence for a Kata Containers failure observed on a production deployment. Use when investigating an incident, reducing a reproducer, checking logs or preparing materials for a bug report — even if the user has not requested an issue. Distinguish incident captures and reproductions, then hand the materials to the user. Use mkdocs-docs when editing documentation under docs/.
---

# Production field reports

Follow `AGENTS.md`, including the existing publication rules, and use
`docs/how-to/report-a-production-failure.md` as the checklist. These instructions
collect evidence; they do not authorize publishing a report or submitting code.

## Identify the event

Name the original event (for example, a host reboot, container manager restart,
sandbox recreation or crash) separately from any subsequent reproduction.
Record the exact versions, configuration changes and code changes involved.

For a claim about an actual execution or operational capture, label the
evidence as one of:

- **Reproduced**: executed and demonstrated the failure.
- **Observed**: captured during operation.

Keep source-only analysis distinct from these execution and capture results.

Preserve original evidence before a disruptive reproduction. Keep incident
captures and later reproduction separate; do not discard useful observations
merely because debug was not enabled at the time.

## Locate the failure

Ask which component owns the failed operation: container manager, shim, guest
agent or hypervisor. Record the applicable API operation and actual return or
error, with the component that produced it. Use the runtime comparison map in
`AGENTS.md` to locate both implementations where relevant. Check whether source
from `main` is the deployed code or only a comparison.

Record only execution results actually obtained, with the relevant command,
input, component version or artifact digest, output and untested conditions.

Read the troubleshooting section in the [Developer
Guide](../../../docs/Developer-Guide.md) for debug settings,
`kata-collect-data.sh`, journal logs and log analysis. Review
captures before sharing them, as the bug template requires. Do not expose
secrets, credentials, private keys or private production data.

## Hand over

Give the human the assembled evidence using the checklist's sections. Include
the proposed reproducer and its verification status. Do not publish, submit or
open a pull request on the user's behalf. Let the user decide how to write and
submit the final report.
