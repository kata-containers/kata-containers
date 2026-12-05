# Report a Production Failure

If the evidence suggests an isolation breach or other security vulnerability,
follow the [security policy's private reporting instructions](https://github.com/kata-containers/kata-containers/blob/main/SECURITY.md#how-to-report).
Do not open a public GitHub issue or pull request for it.

Use this checklist with the [bug report
template](https://github.com/kata-containers/.github/blob/main/.github/ISSUE_TEMPLATE/bug_report.md)
when a failure occurred on a production deployment. It supplements the existing
reproducer and environment requirements with the event, evidence provenance,
and component behavior that help identify the failing state transition.

The conventions for logging, reproducers, code comments, and tests remain in
the [Developer Guide](../Developer-Guide.md#troubleshoot-kata-containers),
[code review advice](../code-pr-advice.md) and [unit test
advice](../Unit-Test-Advice.md). Follow those documents rather than substituting
this checklist for them.

## 1. Identify the trigger

Name what happened immediately before the failure: a host or guest reboot,
container manager restart, sandbox or pod recreation, node drain, or crash.
These are distinct operations and may leave different state behind.

Distinguish the original event from a later attempt to reproduce it. State
which steps were executed, on which versions, and which were not. If an event
cannot safely or practically be reproduced, say so; a partial reproduction and
a documented limitation are useful evidence.

Provide the smallest reproducer that demonstrates the failure, with the
versions and environment required by the bug template and the [repository's
agent guide](https://github.com/kata-containers/kata-containers/blob/main/AGENTS.md).
Do not submit a hypothetical reproducer as though it had been executed.

## 2. Preserve evidence provenance

Preserving existing incident evidence precedes changing the system to recreate
the failure. Enabling debug or reproducing a problem on production may require
a separately planned, safe operation and must not be necessary merely to
complete this checklist.

For a claim about an actual execution or operational capture, identify its
origin:

- **Reproduced**: the steps were executed and demonstrated the failure.
- **Observed**: the event was captured during operation; no reproduction is
  claimed.

Keep source-only analysis distinct from these execution and capture results.

For each relevant capture, provide the collection procedure, component or
source, and a bounded time interval. Refer to the [Developer
Guide](../Developer-Guide.md#troubleshoot-kata-containers) for debug settings,
`kata-collect-data.sh`, journal logs and log analysis. Keep the relevant
verbatim error or state transition in the report; attach larger captures where
appropriate rather than replacing them with a paraphrase.

Review collected output for private or sensitive information before sharing
it, as required by the bug template. Identify omissions or redactions; do not
silently edit an error message or its outcome.

## 3. Locate the failing component boundary

Describe the operation whose result differed from the expected result. For a
sandbox lifecycle problem, this may be a container manager call to the shim, a
shim request to the guest agent, or a hypervisor operation. Where known,
include the CRI or shim task-service operation, such as `Kill`, `Wait`,
`State`, `Delete`, `StopContainer` or `StopPodSandbox`, and its observed
result.

For example:

| Operation | Expected | Observed |
|---|---|---|
| `<operation>` | `<expected result>` | `<actual result>` |
| `<component request>` | `<expected state transition>` | `<observed error or stop point>` |

This table is illustrative only; it is not a claim about any particular bug.
Substitute calls and results established by the evidence for the specific
failure.

Link or name the relevant source paths and the commit or version examined.
The [runtime comparison
map](https://github.com/kata-containers/kata-containers/blob/main/AGENTS.md#how-to-look)
in the repository's agent guide identifies Go and Rust runtime counterparts.
For other components, including the guest agent, consult its
[project overview](https://github.com/kata-containers/kata-containers/blob/main/AGENTS.md#project-overview).
Explain whether `main` is the
version that failed or is being inspected only for comparison. Do not present
an observed return value and a suspected cause as the same kind of evidence.

## 4. Record execution and validation separately

For a proposed test, fix or workaround, retain the command and inputs, tested
commit or artifact digest, observed result, relevant output and untested
conditions. Report a lint check, unit test, integration test and production
reproduction as separate results. Include recovery steps actually attempted,
and their effects, where relevant to the bug.

Keep any code change focused on the behavior being changed. Follow the existing
[comment and test guidance](../code-pr-advice.md): explain non-obvious intent
and add appropriate tests rather than inserting incident narrative or unrelated
comments throughout the implementation.

## 5. Include only relevant operating context

Mention operating details needed to interpret the trigger, such as whether a
planned host reboot included draining the node, or whether a container manager
restart was routine maintenance or incident recovery. Avoid unrelated
production details.

Use the [project glossary](https://github.com/kata-containers/kata-containers/blob/main/Glossary.md)
for project concepts and component names. Explain any deployment-local term
that must be mentioned, without suggesting it is upstream project terminology.
