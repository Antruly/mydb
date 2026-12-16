# Documentation Scope and Versions

Product guides in this checkout describe its current source behavior. Use the
documentation from the matching Git tag when operating a downloaded release.
[Release notes](README.md#getting-started-and-deployment) and dated benchmark
reports keep their identified versions, settings and evaluation boundaries.

The current package version is `1.1.1`, officially released on December 15,
2026. The [published release](https://github.com/yzsind/wodenbase/releases/tag/v1.1.1)
provides PGO packages, build information and SHA-256 checksums. See the
[1.1.1 release notes](release-notes-1.1.1.md) for changes and upgrade steps. Read
[current source changes](current-source.md) and
[changing versions](changing-versions.md) before reusing a data directory,
restoring a physical backup, or connecting native replicas. A product version
string alone does not establish physical compatibility.

## Product naming and historical evidence

Current guides, examples, configuration templates and machine-readable
references use `wodenbase` and its `WB_*`, `wb_*` and `Wb_*` interfaces.
Keep the English and Chinese project READMEs, client manual, deployment guides
and Docker Hub publication copy consistent when these interfaces change.

Historical release notes and benchmark reports use the wodenbase product name.
Preserve measurement dates, source revisions, raw build identifiers, format
signatures and published asset URLs so that results and downloads remain
verifiable. A naming update does not establish a new measurement.
Local development paths under `/tmp/mydb` follow repository policy and are not
product interfaces. The Docker Hub publication copy uses absolute public links
so that it can be pasted outside this repository.

## Documentation contracts

Describe wodenbase through supported capabilities, application benefits and
practical deployment steps. Keep product introductions positive and specific.
State compatibility, resource, security and migration requirements where they
help users choose and operate the database. Tie claims to implementation and
reproducible evidence, and preserve the original scope of historical results.

The [feature overview](feature-overview.md) summarizes capabilities, and the
[MySQL compatibility reference](mysql80-compatibility.md) describes supported
behavior and intentional differences. A listed MySQL-shaped metadata object
does not imply that its corresponding subsystem is implemented. Unsupported
SQL and protocols return explicit errors within the documented boundaries.

Machine-readable [startup options](configuration-registry.md),
[storage formats](storage-format-versions.md), [extension errors](error-codes.md),
[metadata](mysql80-metadata-compat-matrix.json),
[protocol](mysql80-protocol-compat-matrix.json) and [REST contracts](rest-openapi.json)
accompany the usage guides. When prose and behavior disagree, source code and
tests are authoritative; include the exact build and a reproducible example
when [reporting a documentation issue](reporting-issues.md).
