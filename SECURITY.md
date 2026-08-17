# Security Policy

hyper (and related projects in hyperium) take security seriously, and greatly appreciate responsible disclosure.

## Report a security issue

To report a security issue in hyper, or another crate in the hyperium organization, please [report a new draft GitHub Security Advisory](https://github.com/hyperium/hyper/security/advisories/new). We appreciate you keeping in mind our [AI Policy](./docs/AI_POLICY.md) when reporting.

We will discuss it privately with you. hyper maintainers will determine the impact and release details. Participation in security issue coordination is at the discretion of hyper maintainers.

## Scope

### What is just a bug?

Here are some examples we usually treat as ordinary bugs or leave to the application.

- The application needs a stricter limit than the default and can set one. Workarounds using unrelated settings don't count.
- The application waits indefinitely without a timeout or buffers an entire body without setting a size limit.
- The application breaks a documented API rule and gets the result the docs warn about.
- The report only describes the known downside of a documented design choice.
- A code comment, TODO, or public issue already describes the problem, and the report adds no new security information.
- The only impact is slower performance (degradation of service).
- Denial of service. In some cases we may classify it as a vulnerability with Low severity.

If in doubt, please report it privately.

## Severity

We judge severity mainly by the harm to users. We also consider the project's threat model, which supported configurations are affected, and how hard the issue is to exploit in practice.

We don't use severity ratings suggested by reporters. We don't find CVSS useful either. Neither affects how we respond, when we release a fix, what we say in an advisory, or whether we file one with RustSec.

When we release fixes, we will include an advisory ourselves if necessary. The lack of an advisory means we consider the issue an ordinary bug. In those cases, please don't request a RustSec advisory or CVE. If you have new information about the security impact, please share it with us privately.

## Reproduction

Please include a minimal reproducer in your private report if you can. A unit or integration test is ideal.

We don't extract zip files or run arbitrary code on our machines.

## Transparency

We are committed to transparency in the security issue disclosure process. Advisories will be disclosed publicly once a patch is released, and if appropriate, added to the RustSec advisory database.
