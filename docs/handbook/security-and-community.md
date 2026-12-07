# Security and community

The engine and the adapters ship their own security, ownership, and community files, so contributors and coding agents see them in a local clone. The other repositories (`site`, `auditstream-lab`, `homebrew-tap`) inherit `SECURITY.md`, `CODE_OF_CONDUCT.md` and `SUPPORT.md` from `auditstream/.github`.

| File | Content | Status |
| --- | --- | --- |
| `LICENSE` | MIT, per repository; GitHub cannot inherit it | Done |
| `SECURITY.md` | Repo-specific supported versions in the engine and the adapters, organization-wide text elsewhere; GitHub Private Vulnerability Reporting + `security@auditstream.dev`, 3 business day acknowledgment target, and verified reproducer rule for AI-found reports | Done |
| `CODE_OF_CONDUCT.md` | Contributor Covenant 3.0, with the maintainers as enforcement contacts at `conduct@auditstream.dev` | Done |
| `SUPPORT.md` | Questions go to GitHub Discussions, community chat to Discord (`auditstream.dev/discord`), bugs to Issues, security reports to Private Vulnerability Reporting | Done |
| `.github/CODEOWNERS` | Per repository (GitHub cannot inherit `CODEOWNERS`); `* @auditstream/maintainers` (the organization team of the maintainers) | Done |
| `.github/VULNERABILITY_REPORT.yml` | Custom GitHub Private Vulnerability Reporting form tailored to engine/SQL/CLI reports | Done |

Why the engine and the adapters ship their own: GitHub cannot inherit `LICENSE` or `.github/CODEOWNERS` from an organization `.github` repository, `SECURITY.md` and `.github/VULNERABILITY_REPORT.yml` carry repository-specific version and component details, and keeping `CODE_OF_CONDUCT.md` and `SUPPORT.md` in the repository ensures every local clone and coding agent can read them directly.

Licensing: no CLA and no DCO, by choice. Under section D.6 of GitHub's terms of service, a contribution to a repository with a license notice is licensed under that license. That grants no right to relicense later, which this project accepts.

## Embargoed security fixes

A security fix stays private until its release, so it is developed in the temporary private fork of its advisory. Four rules of the normal process would disclose the defect before the fix, or cannot run there, and are replaced for such a fix only:

| Normal rule | For an embargoed fix |
| --- | --- |
| A breaking contract change starts with a public RFC and 3 business days of final comments | The RFC text is reviewed in the private fork and published under `rfcs/` together with the advisory. It then stays open for 3 business days; comments that need a change become a follow-up |
| The spec change is merged and released before the code that implements it | Spec and code may merge together and are released in the same window |
| Green CI before merge | GitHub Actions does not run in temporary private forks. The pull request records the output of `cargo xtask ci` (engine) or `pnpm check` (adapters) and of the full test suite on every supported PostgreSQL major version. CI on `main` must be green before the release is tagged and the advisory is published |
| Aim for 400 changed lines or fewer | A fix may be larger when splitting it would leave an unsafe intermediate state. It is one commit per advisory |

Everything else stays the same: one maintainer for `spec/` and `.github/workflows/`, nobody approves their own pull request, agents never approve or merge, and the spec changelog marks breaking changes as `BREAKING`.

Two steps of the merge differ from a normal pull request:

- The `main` ruleset requires checks that never report from the fork, and it has no bypass list. A maintainer adds Repository admin to its bypass list, merges from the advisory, and removes the entry at once. The push to `main` runs CI, which must be green before the release is tagged.
- GitHub titles the squashed commit "Merge commit from fork". `release-plz.toml` and `cliff.toml` treat that title as a fix, so release-plz opens the release pull request with the changelog line "apply the security fix of a private advisory". Edit that line in the release pull request to name the advisory.

One maintainer approves each use of this exception. The approval is recorded in the private advisory with the rules replaced, the reason, the name and the date, and the record is published with the advisory.
