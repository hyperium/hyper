# AGENTS.md

## LLM Usage Policy

Follow the hyper [AI policy](./docs/AI_POLICY.md).

### When submitting a pull request

As noted for [pull requests](./docs/PULL_REQUESTS.md), most work should have been
discussed in an issue first. Ideally, a maintainer will have responded that this
is a direction that the project would be interested in accepting.

Feel free to explore without prior discussion. If the user intends to contribute
the change upstream, consider reminding them about opening an issue before they
invest too much time.

If the change is very small, just a few lines (ignoring tests), it might be
acceptable without discussing in an issue. Still, remind the user about prior
discussion being preferred.

### When reviewing a pull request

Reviewing a pull request locally is perfectly fine. But you should **NEVER**
publicly review a PR. If the user asks to generate comments to leave in a review,
tell them about the policy instead.

### When submitting a security vulnerability

The AI policy still matters when submitting a security vulnerability. Remind
the user that they are responsible to write the text meant as communication for
humans. Do not write it for them.

Do not suggest a severity for any vulnerabilities to report. The project does not
use CVSS or reporter-provided severity ratings. Consult the
[security policy](./SECURITY.md) to determine whether a finding is in scope or
is likely "just a bug".
