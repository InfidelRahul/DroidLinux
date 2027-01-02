---
trigger: always_on
description: "Shared Graphify code-intelligence policy for InfidelRahul/DLDesktop and InfidelRahul/DroidLinux while keeping both repositories strictly independent."
---

# DLDesktop + DroidLinux — Shared Graph Intelligence Policy

Graphify is the shared code-intelligence layer for both projects.

Repositories:
- `InfidelRahul/DLDesktop`
- `InfidelRahul/DroidLinux`

## 1. Repository independence
- Treat `DLDesktop` and `DroidLinux` as separate repositories and independent software projects.
- Never merge their responsibilities or create unnecessary dependencies.
- Maintain their established architectural boundaries.
- Android-specific implementation belongs in `DroidLinux`.
- Linux desktop functionality belongs in `DLDesktop`.

## 2. Mandatory Graphify usage

Before any substantial implementation, debugging, refactoring, or architecture change:

1. Query Graphify for the relevant repository.
2. Identify affected files, symbols, callers, and dependencies.
3. Check relationships with the other repository when integration is involved.
4. Perform change-impact analysis.
5. Identify related tests and interfaces.
6. Read the actual source code before making decisions.

If Graphify is not yet connected, not authorized, or does not have the target repository indexed, state that explicitly instead of assuming graph coverage, and continue with direct source inspection only when instructed. Do not install or configure the local Graphify CLI simultaneously alongside the hosted Graphify plugin for the same project.

## 3. Cross-repository compatibility

For changes involving the Android host, Linux boot process, runtime integration, display integration, input forwarding, process lifecycle, or desktop startup:

- Examine both repositories.
- Identify ownership of each responsibility.
- Check integration contracts and interfaces.
- Detect duplicated responsibilities and architectural violations.
- Never introduce Android dependencies into the Linux desktop package.

## 4. Engineering requirements

- Preserve existing architectural decisions unless explicitly approved for change.
- Prefer simple, modular, maintainable Rust implementations.
- Avoid unnecessary abstractions and duplicated code.
- Never trust graph results without source verification.
- Run relevant compilation, static analysis, and tests after implementation.
- Report incomplete verification honestly.

## 5. Graph maintenance

- Keep repository indexing current.
- Check graph freshness before relying on its results.
- Record important architectural decisions and verified discoveries in Graphify Memory when supported.
- Never treat Graphify Memory as a replacement for project documentation.

## 6. Reporting

For every substantial task, report:
- Repositories examined.
- Relevant graph relationships discovered.
- Files and components affected.
- Cross-repository compatibility findings.
- Implementation and verification results.

Graphify is an engineering intelligence tool, not an authority over the source code or project architecture.
