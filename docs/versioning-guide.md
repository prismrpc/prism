# Versioning and Release Guide for Prism

This guide explains semantic versioning and Git tagging best practices for Prism.

## Semantic Versioning Explained

The format is `MAJOR.MINOR.PATCH` (e.g., `0.1.0`, `1.2.3`):

| Component | When to Bump | Example |
|-----------|--------------|---------|
| **MAJOR** | Breaking changes that require users to modify their code | API endpoint renamed, config format changed |
| **MINOR** | New features that are backwards-compatible | Added new caching strategy, new RPC method support |
| **PATCH** | Bug fixes that are backwards-compatible | Fixed memory leak, corrected error handling |

### Special Rules for 0.x.x Versions

For versions before `1.0.0`, the rules are relaxed:

```
0.x.y = "Development phase, anything can change"
```

- **0.1.0** → Initial public release
- **0.1.1** → Bug fix, or a small addition that does not break anything, for example support for another RPC method
- **0.2.0** → Larger new feature OR breaking change (both OK in 0.x)
- **1.0.0** → "Production ready" - committing to stability

### Pre-release Tags

For testing releases before they're stable:

```
0.1.0-alpha.1  → Very early, likely buggy
0.1.0-beta.1   → Feature complete, needs testing
0.1.0-rc.1     → Release candidate, final testing
0.1.0          → Stable release
```

## Tags

Tags of versions start with `v`, for example `v0.1.0` or `v0.2.0-beta.1`. The release workflow sets them, so do not push them yourself.

## Creating a Release

A merge into `main` with a new version in `Cargo.toml` builds the binaries and Docker images, and publishes them. The [release process](../.github/RELEASE_PROCESS.md) describes the steps.

## Version Strategy Recommendation

| Version | Meaning | When |
|---------|---------|------|
| **0.1.0** | Initial release | First public version |
| **0.1.x** | Bug fixes and small additions | Fix issues found by users, support another RPC method |
| **0.2.0** | Larger new features | Add Kubernetes support, new caching strategies |
| **0.x.0** | Continue iterating | Add features, may have breaking changes |
| **1.0.0** | Stable/Production | When API is stable and confident in the design |

## Staying in 0.x.x

Staying in `0.x.x` is perfectly fine for open-source projects. Many successful projects stay in 0.x for a long time:

- `0.x` signals "still evolving, use with awareness"
- `1.0` is a promise of stability that's hard to take back
- Only go to 1.0 when confident in long-term API stability

## Useful Git Tag Commands

```bash
# List all tags
git tag -l

# List tags matching pattern
git tag -l "v0.1.*"

# Show tag details
git show v0.1.0

# Delete a local tag (if you made a mistake)
git tag -d v0.1.0

# Delete a remote tag (use with caution!)
git push origin --delete v0.1.0

# Checkout a specific tag
git checkout v0.1.0

# Create a branch from a tag (for hotfixes)
git checkout -b hotfix/0.1.1 v0.1.0
```

## See Also

- [Release Process](../.github/RELEASE_PROCESS.md) - Detailed release checklist
- [CHANGELOG.md](../CHANGELOG.md) - Version history
- [Semantic Versioning Specification](https://semver.org/)
