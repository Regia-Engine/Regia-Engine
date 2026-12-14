# Security policy

This page says how to report a security problem in Regia Engine, which versions get fixes, and what happens after
you report.

## Reporting a vulnerability

Report it privately, in either of these ways:

- **By email** to [contact@regiaengine.com](mailto:contact@regiaengine.com), with "Security" in the subject. Only
  the maintainers read it.
- **Through GitHub:** open the repository's **Security** tab and choose **Report a vulnerability**
  ([direct link](https://github.com/Regia-Engine/Regia-Engine/security/advisories/new)), then fill in the form. Only
  you and the maintainers can see the report. If the Security tab has no **Report a vulnerability** button, use
  email.

**Never report a vulnerability in a public issue, discussion or pull request**, and do not publish details until a
fix is released (see [Disclosure](#disclosure)). If you are not sure whether something is a security problem, report
it privately anyway; we would rather close a private report than have a real one sit in public.

A useful report has:

- the Regia version (`regia --version`), or the commit if you built from source;
- the operating system, and the GPU when it matters;
- the part affected: the engine runtime or a packaged game, the editor, the `regia` CLI, networking, asset or package
  loading, the web player, or a project template;
- the steps to reproduce, ideally a small project or input file, and what an attacker gains;
- if machine details help, the output of `regia doctor --redact`. `--redact` replaces your home directory, your user
  name and UUID-shaped IDs (such as GPU adapter UUIDs), but not everything private: device IDs in check names (an
  iOS device's UDID), SDK paths outside your home directory and a remote display host stay. Read the output and
  remove anything you do not want to share before you send it.

## Supported versions

Regia Engine has not reached 1.0. Security fixes go to the **latest release line**: the newest `0.N` minor version
on the [Releases](https://github.com/Regia-Engine/Regia-Engine/releases) page gets a patch release (`0.N.x`). Fixes
also land on `main`.

| Version | Security fixes |
|---|---|
| The latest release line (newest `0.N.x`) | Yes |
| Older release lines | No: upgrade to the latest line (`regia upgrade-project` updates a project's files) |
| Unreleased commits on `main` | Fixed on `main`, not announced separately |

## What happens after you report

- **Acknowledgment:** a maintainer replies to the report within 7 days.
- **Assessment:** within 14 days of the report we tell you whether we accept it as a vulnerability, how severe we
  think it is, and what we plan to do. If we decline it, we say why.
- **Fix:** we work on the fix privately (for a GitHub report, in a private fork attached to the advisory) and may
  invite you to check the fix. We keep you updated at least every 14 days until it ships.
- **Release:** the fix ships as a patch release of the latest line, and we publish a GitHub security advisory
  (with a CVE when one applies) at the same time.
- **Credit:** the advisory credits you by your GitHub account or the name you give us, unless you ask to stay
  anonymous.

## Disclosure

We follow coordinated disclosure. Please keep the details private until the advisory is published, or for 90 days
after your report, whichever comes first. If a fix needs longer, we will explain why on the report and agree a new
date with you. If the problem is already being exploited or is public, say so in the report and we will move faster.

## Scope

In scope: the code in this repository (the engine crates, the editor, the `regia` CLI, the tools, shaders and
project templates) and the release builds we publish.

Out of scope:

- games and tools that other people build with Regia: report those to their developers;
- vulnerabilities in a third-party dependency alone: report them to that project; if Regia is affected, tell us too;
- problems that need an attacker who already controls the machine or the user's account.
