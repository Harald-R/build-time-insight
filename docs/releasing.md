# Releasing

Releases are built by the `Release` GitHub Actions workflow when a version tag
is pushed. No release artifacts need to be built locally.

0. (Optional) Update all dependencies.

1. Set the new version in `Cargo.toml` and refresh `Cargo.lock`:

   ```sh
   cargo check
   ```

2. Add an entry to `CHANGELOG.md` for the new version.

3. Run the checks:

   ```sh
   cargo fmt --all --check
   cargo clippy --all-targets -- -D warnings
   cargo test --release
   ```

4. Commit and push the release commit:

   ```sh
   git add Cargo.toml Cargo.lock CHANGELOG.md
   git commit -m "Release vX.Y.Z"
   git push origin main
   ```

5. Tag the commit and push the tag:

   ```sh
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

6. Wait for the `Release` workflow to finish. It builds the platform archives
   and installers with cargo-dist and creates the GitHub Release using the
   changelog.

Tags with a prerelease suffix, such as `vX.Y.Z-rc.1`, are supported and produce
a prerelease.
