# Code Signing Policy

## Signing Status

Free code signing is planned/applied for via **SignPath Foundation** ([signpath.org](https://signpath.org)). Releases generated before approval remain unsigned on GitHub Releases and include `SHA256SUMS.txt` checksums for integrity verification.

Free code signing provided by [SignPath.io](https://signpath.io), certificate by [SignPath Foundation](https://signpath.org) *(once active)*.

## Scope & Build Pipeline

- Only release binaries built transparently from this public repository (`Eureka-o/MagicDeck`) on **GitHub-hosted Actions runners** (`.github/workflows/build.yml`) are eligible for signing:
  - `MagicDeck.exe`
  - `MagicDeck-Setup-win-x64.exe`
- Every signed production release requires manual approval by a project maintainer before publishing.
- Signed builds do not bundle closed-source vendor binaries or telemetry modules. System configuration changes (BIOS/WMI settings, fan curves, OEM service compatibility mode) are opt-in or clearly documented, and a full uninstaller is provided (`--uninstall` / Windows Apps & Features).

## Team Roles

| GitHub User | Roles |
| --- | --- |
| `Eureka-o` | Maintainer, Committer, Reviewer, Approver |

Changes submitted by external contributors are reviewed by a maintainer before merging and signing.
