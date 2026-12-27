# GitHub Collector

[![build](https://github.com/please-behave/github-collector/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/please-behave/github-collector/actions/workflows/ci.yml) [![audit](https://github.com/please-behave/github-collector/actions/workflows/dependency-audit.yml/badge.svg?branch=main)](https://github.com/please-behave/github-collector/actions/workflows/dependency-audit.yml) [![release](https://img.shields.io/github/v/release/please-behave/github-collector?display_name=tag&sort=semver)](https://github.com/please-behave/github-collector/releases) [![license](https://img.shields.io/badge/license-PolyForm%20Noncommercial%201.0.0-3949ab.svg)](https://polyformproject.org/licenses/noncommercial/1.0.0/)

[![tests](https://christianpflugradt.github.io/badges-and-stuff/please-behave-github-collector/tests.svg)](https://christianpflugradt.github.io/badges-and-stuff/) [![coverage](https://christianpflugradt.github.io/badges-and-stuff/please-behave-github-collector/coverage.svg)](https://christianpflugradt.github.io/badges-and-stuff/) [![LOC](https://christianpflugradt.github.io/badges-and-stuff/please-behave-github-collector/loc.svg)](https://christianpflugradt.github.io/badges-and-stuff/)

The GitHub collector supplies repository inventory and default-branch observations to the Please Behave ledger. See the [shared Why](https://github.com/please-behave/why) for the product's purpose and design.

To run it, use a version of the [Please Behave platform](https://github.com/please-behave/platform): it names versions of all components that were tested together and explains the installation.

The collector runs periodic GitHub syncs and sends each completed scope to
the ledger's internal platform-sync endpoint. See the [collector requirements](why/README.md)
for its configuration and GitHub API behavior. An optional variable that is
set but empty counts as unset.

GitHub requests honor `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` and pass a proxy only as
an encrypted tunnel. The ledger is always reached directly.

`github-collector healthcheck` asks the collector in the same container
whether it is healthy. It exits with 0 while every scope reached the ledger
within the last three polling intervals plus one hour, by default 75 minutes,
and otherwise with 1 and one line on standard error that says why. A start
counts like a delivery, so a new collector is healthy at first. The hour covers
a pause that GitHub's rate limit demands. The command needs no port, no
writable file system and no setting other than the environment of the
container. The image declares no `HEALTHCHECK`; the setup that runs the
container decides whether and how often to call it, for example as
`["CMD", "/usr/local/bin/github-collector", "healthcheck"]`. A restart does not
repair a wrong token, so prefer an alert to an automatic restart.

Collecting the collaborators of a repository requires that the account behind
the credential has **write**, **maintain** or **admin** access to that
repository and, for an organization's repository, is a member of the
organization. Without it the collector logs a warning and reports no access for
the repository, so the ledger grants nobody access through it. If this affects
all repositories, nobody can sign in to the cockpit. The credential itself
needs, for every repository in scope:

- Fine-grained personal access token: the repository permissions
  **Metadata: read** and **Contents: read**. The token stays read-only; only
  its account needs write access.
- Classic personal access token: the scopes `repo` and `read:org`. `repo`
  includes write access, because GitHub offers no narrower scope for this.

[GitHub repository collaborators](https://docs.github.com/en/rest/collaborators/collaborators#list-repository-collaborators),
[GitHub fine-grained token permissions](https://docs.github.com/en/rest/authentication/permissions-required-for-fine-grained-personal-access-tokens#repository-permissions-for-metadata)

Collecting organization owners for an `owner/*` scope requires the organization
permission **Members: read** for fine-grained personal access tokens and GitHub
Apps, or the `read:org` scope for classic personal access tokens. Use a
credential that can read concealed as well as public organization members.
[GitHub organization members](https://docs.github.com/en/rest/orgs/members#list-organization-members)

Collecting custom properties for an organization `owner/*` scope requires the
organization permission **Custom properties: read** for fine-grained personal
access tokens and GitHub Apps, or organization membership for classic personal
access tokens. Without it the properties are reported as unknown and the rest
of the sync proceeds. Personal accounts have no custom properties.
[GitHub custom property values](https://docs.github.com/en/rest/orgs/custom-properties#list-custom-property-values-for-organization-repositories)

The collector reports the path of each repository's CODEOWNERS file, the first
of `.github/CODEOWNERS`, `CODEOWNERS` and `docs/CODEOWNERS` on the default
branch, or `null` when none exists. It looks up the three paths through the
GraphQL API and asks only for object IDs, never for file contents. The
credential needs no permission beyond the repository contents read that the
head observations already use.
