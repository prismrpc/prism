# Prism Release Process

This document describes how to create a new release of Prism.

## Version Numbering

Prism follows [Semantic Versioning](https://semver.org/):

- **MAJOR.MINOR.PATCH** (e.g., `0.1.0`, `1.2.3`)
- While in `0.x.x`: Breaking changes can happen in MINOR bumps
- After `1.0.0`: Breaking changes require MAJOR bump

### When to Bump Each Component

| Change Type | Version Bump | Example |
|-------------|--------------|---------|
| Breaking API/config change | MINOR (0.x) or MAJOR (1.x+) | Changed config format |
| New feature | MINOR | Added new caching layer |
| Bug fix | PATCH | Fixed memory leak |
| Documentation only | No release needed | - |

## Creating a Release

A merge into `main` releases the version in `Cargo.toml`, if that version has no tag yet. The tag is set at the end, so do not push it yourself.

### 1. Open a pull request with the new version

Create a branch from `develop`, change the version in these files, and open a pull request against `develop`:

- `Cargo.toml` (section `[workspace.package]`), and `Cargo.lock` with `cargo update --workspace`
- `CHANGELOG.md`: move the entries of `[Unreleased]` into a section for the version
- `Dockerfile`, `docker/docker-compose.prod.yml` and `docs/deployment.md`

`.github/scripts/check-version.sh` finds files that were missed. It also runs for every pull request.

### 2. Merge `develop` into `main`

This starts the release workflow:

1. Build the binaries and Docker images for all platforms, and start each binary once
2. Create a draft release with all files, which only maintainers can see
3. Push the Docker images
4. Make the release public, which sets the tag
5. Attach the list of components (SBOM), and check that the published files and images run

If step 1 or 2 fails, nothing is public. A merge without a new version releases nothing.

### Dry run

If a pull request changes the build or the release workflow, build everything without publishing:

```bash
gh workflow run release.yml --ref your-branch -f dry_run=true
```

This skips steps 2 to 5.

## Pre-release Versions

Use a version such as `0.2.0-alpha.1`, `0.2.0-beta.1` or `0.2.0-rc.1`. Pre-releases:
- Are marked as "Pre-release" on GitHub
- Docker images tagged but NOT marked as `latest`
- Good for community testing before stable release

## Hotfix Process

For urgent fixes to a released version, without the other changes on `develop`:

```bash
# Create a branch from the tag, fix the bug, and change the version as described above
git checkout -b hotfix/0.1.1 v0.1.0
git push origin hotfix/0.1.1

# Release the version of this branch
gh workflow run release.yml --ref hotfix/0.1.1 -f dry_run=false
```

This also moves `latest` to the hotfix. Then merge the fix into `develop`.

## Version History Guidelines

### 0.1.x Series (Current)
- Initial public release
- API may change between minor versions
- Focus on stability and documentation

### Future 1.0.0
Consider releasing 1.0.0 when:
- API is stable and well-documented
- Production deployments are successful
- Community feedback is incorporated
- You're confident in backwards compatibility commitment

## Troubleshooting

### Nothing was released after a merge into `main`
- The job "Get Version" says why. Usually the version in `Cargo.toml` already has a tag

### A job failed
- If the reason was temporary, use "Re-run failed jobs"
- Otherwise fix it with a pull request. The next merge into `main` updates the draft and continues with the same version, as long as it has no tag

### "Publish Release" failed with "Resource not accessible by integration"
- GitHub does not let a workflow tag a commit that changes workflow files, unless it is the newest commit of a branch. This can happen if something else was merged into `main` in the meantime
- Set the tag on the commit of the release run yourself, then use "Re-run failed jobs"

### Docker image not published
- Check GitHub Actions logs for errors
- Verify `packages: write` permission in workflow
- Ensure repository is public or package settings allow access

### Binary checksum mismatch
- Re-download the file
- Check for incomplete download
- Verify correct platform binary
