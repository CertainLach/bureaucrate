# Changelog

<!-- bureaucrate goes here -->

## [v0.12.4] 2026-12-28

### Bugfixes

- Release packages when a used pnpm catalog entry changes

  A changed entry of the default or a named catalog in `pnpm-workspace.yaml` gives a patch release to every package using it in `dependencies`, `optionalDependencies` or `peerDependencies`, with the new range in its changelog.

## [v0.12.3] 2026-12-09

### Added features

- Interactive mode

### Bugfixes

- History merging

## [v0.12.2] 2026-11-25

### Bugfixes

- Updated jj signing

## [v0.12.1] 2026-11-16

### Other changes

- build: Update dependencies
