# Releasing

Releases are built by the `Release` GitHub Actions workflow when a version tag
is pushed. No release artifacts need to be built locally.

1. Create a release branch from the latest `main`:

   ```sh
   git switch main
   git pull
   git switch -c release/vX.Y.Z
   ```

2. (Optional) Update all dependencies on the release branch.

3. Set the new version in `Cargo.toml` and refresh `Cargo.lock`:

   ```sh
   cargo check
   ```

4. Add an entry to `CHANGELOG.md` for the new version.

5. Run the checks:

   ```sh
   cargo fmt --all --check
   cargo clippy --all-targets -- -D warnings
   cargo test --release
   ```

6. Commit and push the release branch:

   ```sh
   git add Cargo.toml Cargo.lock CHANGELOG.md
   git commit -m "Release vX.Y.Z"
   git push -u origin release/vX.Y.Z
   ```

7. Open a pull request from `release/vX.Y.Z` into `main` and merge it after CI
   passes. Keep the PR limited to the release changes. Do not tag the release
   before the PR is merged.

8. After the PR is merged, update `main` and tag the merge commit:

   ```sh
   git switch main
   git pull
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

9. Wait for the `Release` workflow to finish. It builds the platform archives
   and installers with cargo-dist and creates the GitHub Release using the
   changelog.

Tags with a prerelease suffix, such as `vX.Y.Z-rc.1`, are supported and produce
a prerelease.
