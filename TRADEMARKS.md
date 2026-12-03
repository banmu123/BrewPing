# Trademarks and Brand Guidance

## Scope

This document separates two things that are easy to conflate: the MIT license that covers
BrewPing's **source code**, and the project's guidance on using the **BrewPing name, logo and
project branding**. The code license and the brand guidance are independent. Nothing below changes
the terms of the MIT License or adds conditions to it.

## Source Code License

BrewPing's source code is licensed under the MIT License. The MIT License permits use, modification,
and redistribution of the software, subject to its terms — including retaining the copyright and
permission notices. No permission from the original authors is required to use, fork, modify, or
redistribute the code.

The MIT License does not, by itself, grant permission to use BrewPing's name, logo, or other brand
identifiers as an indication of official affiliation or endorsement.

The sections that follow state the project's policy and expectations about branding. They are not
additional conditions on the MIT License and do not restrict any right that the MIT License grants.

## BrewPing Name and Logo

BrewPing's name, logo, and project branding are distinct from the project's MIT-licensed source
code.

The code license does not automatically grant a trademark or branding license. Use of these
identifiers must not imply that a third-party product is an official BrewPing release, is endorsed
by the BrewPing project, or is maintained by the original project team.

This document does not claim that "BrewPing" is a registered trademark, nor does it attempt to
prohibit every use of the word. Whether a particular use infringes a trademark is a question of
applicable law, not something this policy decides.

## Forks and Modified Versions

Forks and modified versions are permitted under the MIT License.

When distributing a modified version, developers should clearly identify their own project or fork,
describe material changes where appropriate, and avoid presenting it as the official BrewPing
distribution.

Third-party distributions are not official BrewPing releases unless explicitly authorized by the
project. "Official" here describes the project's own distribution channels and authorization; it is
not a claim that other distributions are prohibited or are not allowed under the code license.

## Third-Party Names and Trademarks

BrewPing **drives** command-line coding agents that you installed yourself. It does not bundle,
redistribute, or relicense any of them, and it is **not affiliated with, endorsed by, or sponsored
by** the companies behind them.

The names below appear in this repository, in the app UI, and in the documentation **only to
describe compatibility** — which agent BrewPing can detect and run. All rights belong to their
respective owners.

| Name | Owner (as commonly attributed) | How BrewPing refers to it |
|---|---|---|
| OpenCode | The OpenCode project | Detects the `opencode` CLI and reads `~/.config/opencode/opencode.json` |
| Claude, Claude Code | Anthropic PBC | Detects the `claude` CLI and reads `~/.claude/settings.json` |
| Codex, Codex CLI | OpenAI | Detects the `codex` CLI and reads `~/.codex/config.toml` |
| pi | The pi project (`@earendil-works/pi-coding-agent`) | Detects the `pi` CLI and reads `~/.pi/agent/*.json` |

Notes:

- Installer commands in the READMEs point at **each vendor's own distribution channel**. BrewPing
  does not host or mirror any of them.
- The ownership column records the owner commonly attributed to each name at the time of writing.
  It is **not** a statement about trademark registration status; if a name is used incorrectly here,
  a correction is welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).

## Questions and Corrections

If you are unsure whether a particular use of the BrewPing name or logo is appropriate, or if you
find an inaccuracy in this document, open an issue or a pull request — see
[CONTRIBUTING.md](CONTRIBUTING.md). This document states the project's policy; it is not legal
advice and does not override applicable trademark law.
